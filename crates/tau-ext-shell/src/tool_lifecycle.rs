//! Bounded lifecycle state for admitted model tool calls.

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};

use tau_proto::{AgentId, Event, ToolCallId, ToolCancelled, ToolName, ToolType};

use crate::Output;
#[cfg(unix)]
use crate::forwarding::shared::Registry;

/// Shared cancellation state for pre-effect and actively cancellable model
/// calls.
#[derive(Clone, Default)]
pub(crate) struct ToolCancellationState {
    /// Per-load authority for live socket controls.
    #[cfg(unix)]
    pub(crate) sockets: Registry,
    /// Bounded lifecycle authority for every admitted scheduled model call.
    pub(crate) lifecycles: ToolLifecycleRegistry,
    /// Cancellation senders for shell and search effects currently executing.
    pub(crate) running_calls: Arc<Mutex<HashMap<ToolCallId, mpsc::Sender<()>>>>,
}

/// Registry that keeps cancellation authoritative across scheduler and lock
/// handoffs.
#[derive(Clone, Default)]
pub(crate) struct ToolLifecycleRegistry {
    /// Live calls indexed by their harness call identifier.
    inner: Arc<Mutex<HashMap<ToolCallId, Arc<Entry>>>>,
    #[cfg(test)]
    /// Deterministic handoff barriers installed by focused race tests.
    hooks: Arc<Mutex<TestHooks>>,
}

/// One admitted call's shared lifecycle authority.
#[derive(Clone)]
pub(crate) struct ToolLifecycle {
    /// State shared with cancellation processing.
    entry: Arc<Entry>,
}

/// Whether a retired owner's tool routes still need terminal reports.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AgentRetirement {
    /// Tracked start completed, but the harness retains background routes.
    DelegateReturned,
    /// The owner has left and its routes are gone.
    Unloaded,
}

/// Result of processing a cancellation against a live lifecycle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CancelOutcome {
    /// Cancellation won before the call crossed the effect-start boundary.
    PreventedEffect,
    /// The effect had started, so existing active cancellation must be
    /// signalled.
    EffectStarted,
}

/// Shared state and report metadata for one admitted model call.
struct Entry {
    /// Call identifier used for registry cleanup and cancellation reports.
    call_id: ToolCallId,
    /// Local tool name; the scoped output maps it back to the wire name.
    tool_name: ToolName,
    /// Agent that owns the admitted call.
    agent_id: AgentId,
    /// Output scope captured when the call was admitted.
    tx: Output,
    /// Registry owning this entry while the call remains live.
    registry: Weak<Mutex<HashMap<ToolCallId, Arc<Entry>>>>,
    /// Atomic lifecycle winner protected by one short critical section.
    state: Mutex<State>,
    /// Retirement or disable revokes pending manual admission after effect
    /// start.
    manual_admission_revoked: AtomicBool,
    #[cfg(test)]
    /// Registry-scoped deterministic handoff barriers.
    hooks: Arc<Mutex<TestHooks>>,
}

#[derive(Clone, Copy)]
enum State {
    /// The call has not started an externally visible effect.
    BeforeEffect,
    /// The effect started; the flag remembers cancellation during sender
    /// handoff.
    EffectStarted { cancel_requested: bool },
    /// A terminal path won; successful publication or shutdown removes the
    /// registry entry.
    Terminal,
}

#[cfg(test)]
#[derive(Default)]
/// Registry-scoped deterministic barriers used only by lifecycle race tests.
struct TestHooks {
    /// Barrier after scheduler dequeue and before ordinary dispatch.
    after_dequeue: Option<TestHandoff>,
    /// Barrier after lock acquisition and before effect start.
    after_lock: Option<TestHandoff>,
    /// Barrier after effect start and before active sender registration.
    before_active_registration: Option<TestHandoff>,
    /// Barrier between blocker diagnostics and progress submission.
    before_wait_progress: Option<TestHandoff>,
    /// Test coordination between lifecycle retirement and lock cleanup.
    before_lock_sweep: Option<Box<dyn FnOnce() + Send>>,
    /// Barrier before manual or automatic lock registration.
    before_lock_waiter_registration: Option<TestHandoff>,
}

#[cfg(test)]
/// One deterministic worker-to-test handoff barrier.
struct TestHandoff {
    /// Notification that the worker reached the handoff.
    reached: mpsc::SyncSender<()>,
    /// Permission for the worker to leave the handoff.
    resume: mpsc::Receiver<()>,
}

impl ToolLifecycleRegistry {
    /// Admit one scheduled model call into the bounded live-call registry.
    pub(crate) fn admit(
        &self,
        call_id: ToolCallId,
        tool_name: ToolName,
        agent_id: AgentId,
        tx: Output,
    ) -> ToolLifecycle {
        let entry = Arc::new(Entry {
            call_id: call_id.clone(),
            tool_name,
            agent_id,
            tx,
            registry: Arc::downgrade(&self.inner),
            state: Mutex::new(State::BeforeEffect),
            manual_admission_revoked: AtomicBool::new(false),
            #[cfg(test)]
            hooks: Arc::clone(&self.hooks),
        });
        self.inner
            .lock()
            .expect("tool lifecycle registry lock poisoned")
            .insert(call_id, Arc::clone(&entry));
        ToolLifecycle { entry }
    }

    /// Install a deterministic scheduler-dequeue handoff barrier for one test.
    #[cfg(test)]
    pub(crate) fn pause_after_dequeue(
        &self,
        reached: mpsc::SyncSender<()>,
        resume: mpsc::Receiver<()>,
    ) {
        self.hooks
            .lock()
            .expect("tool lifecycle test hooks poisoned")
            .after_dequeue = Some(TestHandoff { reached, resume });
    }

    /// Install a deterministic lock-acquired handoff barrier for one test.
    #[cfg(test)]
    pub(crate) fn pause_after_lock(
        &self,
        reached: mpsc::SyncSender<()>,
        resume: mpsc::Receiver<()>,
    ) {
        self.hooks
            .lock()
            .expect("tool lifecycle test hooks poisoned")
            .after_lock = Some(TestHandoff { reached, resume });
    }

    /// Install a deterministic active-sender registration barrier for one test.
    #[cfg(test)]
    pub(crate) fn pause_before_active_registration(
        &self,
        reached: mpsc::SyncSender<()>,
        resume: mpsc::Receiver<()>,
    ) {
        self.hooks
            .lock()
            .expect("tool lifecycle test hooks poisoned")
            .before_active_registration = Some(TestHandoff { reached, resume });
    }

    /// Install a deterministic lock-waiter registration barrier.
    #[cfg(test)]
    pub(crate) fn pause_before_lock_waiter_registration(
        &self,
        reached: mpsc::SyncSender<()>,
        resume: mpsc::Receiver<()>,
    ) {
        self.hooks
            .lock()
            .expect("tool lifecycle test hooks poisoned")
            .before_lock_waiter_registration = Some(TestHandoff { reached, resume });
    }

    /// Pause before admitting automatic wait progress.
    #[cfg(test)]
    pub(crate) fn pause_before_wait_progress(
        &self,
        reached: mpsc::SyncSender<()>,
        resume: mpsc::Receiver<()>,
    ) {
        self.hooks.lock().expect("hooks").before_wait_progress =
            Some(TestHandoff { reached, resume });
    }

    /// Observe whether the worker has dropped its lifecycle before lock
    /// cleanup.
    #[cfg(test)]
    pub(crate) fn before_lock_sweep(
        &self,
        call: &ToolCallId,
        check: impl FnOnce(&dyn Fn() -> bool) + Send + 'static,
    ) {
        let entry = Arc::downgrade(&self.inner.lock().expect("registry")[call]);
        self.hooks.lock().expect("hooks").before_lock_sweep =
            Some(Box::new(move || check(&|| entry.strong_count() == 0)));
    }

    /// Run the installed teardown check outside registry locks.
    #[cfg(test)]
    pub(crate) fn test_before_lock_sweep(&self) {
        let check = self.hooks.lock().expect("hooks").before_lock_sweep.take();
        if let Some(check) = check {
            check();
        }
    }

    /// Process cancellation against the call's single lifecycle authority.
    pub(crate) fn cancel(&self, call_id: &ToolCallId) -> Option<CancelOutcome> {
        let entry = self
            .inner
            .lock()
            .expect("tool lifecycle registry lock poisoned")
            .get(call_id)
            .cloned()?;
        let outcome = {
            let mut state = entry.state.lock().expect("tool lifecycle state poisoned");
            match *state {
                State::BeforeEffect => {
                    *state = State::Terminal;
                    CancelOutcome::PreventedEffect
                }
                State::EffectStarted { .. } => {
                    *state = State::EffectStarted {
                        cancel_requested: true,
                    };
                    CancelOutcome::EffectStarted
                }
                State::Terminal => return None,
            }
        };
        if outcome == CancelOutcome::PreventedEffect {
            entry.report_prevented();
        }
        Some(outcome)
    }

    /// Disable invalidates pending manual updates, even across re-enable.
    pub(crate) fn revoke_manual_admissions(&self) {
        let registry = self
            .inner
            .lock()
            .expect("tool lifecycle registry lock poisoned");
        for entry in registry.values() {
            entry
                .manual_admission_revoked
                .store(true, Ordering::Release);
        }
    }

    /// Prevent queued or pre-effect work at tracked completion or unload.
    ///
    /// Active work retains its entry until its ordinary terminal path because
    /// agent unload did not previously cancel already-running model tools.
    pub(crate) fn remove_agent(&self, agent_id: &AgentId, reason: AgentRetirement) {
        let entries = {
            self.inner
                .lock()
                .expect("tool lifecycle registry lock poisoned")
                .values()
                .filter(|entry| &entry.agent_id == agent_id)
                .cloned()
                .collect::<Vec<_>>()
        };
        let mut removed = Vec::new();
        for entry in entries {
            entry
                .manual_admission_revoked
                .store(true, Ordering::Release);
            let mut state = entry.state.lock().expect("tool lifecycle state poisoned");
            if matches!(*state, State::BeforeEffect) {
                *state = State::Terminal;
                drop(state);
                removed.push(entry);
            }
        }
        // Claim every prevention before publishing any reports. Never hold
        // a registry or lifecycle lock across output.
        for entry in removed {
            match reason {
                AgentRetirement::DelegateReturned => entry.report_prevented(),
                AgentRetirement::Unloaded => entry.remove_from_registry(),
            }
        }
    }

    /// Stop pre-effect calls and preserve cancellation across active sender
    /// handoff.
    pub(crate) fn prepare_shutdown(&self) {
        let entries = {
            self.inner
                .lock()
                .expect("tool lifecycle registry lock poisoned")
                .values()
                .cloned()
                .collect::<Vec<_>>()
        };
        for entry in entries {
            entry
                .manual_admission_revoked
                .store(true, Ordering::Release);
            let remove = {
                let mut state = entry.state.lock().expect("tool lifecycle state poisoned");
                match *state {
                    State::BeforeEffect => {
                        *state = State::Terminal;
                        true
                    }
                    State::EffectStarted { .. } => {
                        *state = State::EffectStarted {
                            cancel_requested: true,
                        };
                        false
                    }
                    State::Terminal => true,
                }
            };
            if remove {
                entry.remove_from_registry();
            }
        }
    }
}

impl ToolLifecycle {
    /// Checked inside manual admission, serialized with owner lock cleanup.
    pub(crate) fn manual_admission_revoked(&self) -> bool {
        self.entry.manual_admission_revoked.load(Ordering::Acquire)
            || self.effect_cancel_requested()
            || self
                .entry
                .tx
                .dispatch
                .as_ref()
                .is_some_and(|dispatch| dispatch.revoked())
    }

    /// Order detached progress submission against local cancellation, not
    /// wire delivery. Keep diagnostics and waiter cleanup outside this lock.
    pub(crate) fn report_automatic_wait(&self, progress: tau_proto::ToolProgress) -> bool {
        #[cfg(test)]
        self.entry
            .pause_test_handoff(TestHandoffPoint::BeforeWaitProgress);
        let state = self
            .entry
            .state
            .lock()
            .expect("tool lifecycle state poisoned");
        if !matches!(*state, State::BeforeEffect) {
            return false;
        }
        let _ = self.entry.tx.report_tool_progress(progress);
        true
    }

    /// Extend response settlement through asynchronous cleanup after
    /// cancellation.
    pub(crate) fn response_dispatch(&self) -> Option<Arc<crate::response_order::Dispatch>> {
        self.entry.tx.dispatch.clone()
    }

    /// Report cancellation if this call is still before effect start.
    ///
    /// A prior explicit cancellation or shutdown has already made the state
    /// terminal, so this method suppresses duplicate reports on those paths.
    pub(crate) fn report_cancelled_before_effect(&self) {
        let should_report = {
            let mut state = self
                .entry
                .state
                .lock()
                .expect("tool lifecycle state poisoned");
            if matches!(*state, State::BeforeEffect) {
                *state = State::Terminal;
                true
            } else {
                false
            }
        };
        if should_report {
            self.entry.report_prevented();
        }
    }

    /// Claim a terminal error before effect start, unless cancellation won
    /// first.
    pub(crate) fn claim_terminal_before_effect(&self) -> bool {
        {
            let mut state = self
                .entry
                .state
                .lock()
                .expect("tool lifecycle state poisoned");
            match *state {
                State::BeforeEffect => {
                    *state = State::Terminal;
                    true
                }
                State::EffectStarted { .. } => {
                    // ast-grep-ignore: debug-assert-expression-must-not-mutate
                    debug_assert!(false, "pre-effect terminal claimed after effect start");
                    false
                }
                State::Terminal => false,
            }
        }
    }

    /// Pause at the scheduler-dequeue handoff when a focused test installed a
    /// barrier.
    #[cfg(test)]
    pub(crate) fn test_pause_after_dequeue(&self) {
        self.entry
            .pause_test_handoff(TestHandoffPoint::AfterDequeue);
    }

    /// Pause at the lock-acquired handoff when a focused test installed a
    /// barrier.
    #[cfg(test)]
    pub(crate) fn test_pause_after_lock(&self) {
        self.entry.pause_test_handoff(TestHandoffPoint::AfterLock);
    }

    /// Pause before active sender registration when a focused test installed a
    /// barrier.
    #[cfg(test)]
    pub(crate) fn test_pause_before_active_registration(&self) {
        self.entry
            .pause_test_handoff(TestHandoffPoint::BeforeActiveRegistration);
    }

    /// Pause before lock-waiter registration when a focused test
    /// installed a barrier.
    #[cfg(test)]
    pub(crate) fn test_pause_before_lock_waiter_registration(&self) {
        self.entry
            .pause_test_handoff(TestHandoffPoint::BeforeLockWaiterRegistration);
    }

    /// Atomically cross the effect-start boundary if cancellation has not won.
    pub(crate) fn start_effect(&self) -> bool {
        let mut state = self
            .entry
            .state
            .lock()
            .expect("tool lifecycle state poisoned");
        match *state {
            State::BeforeEffect => {
                *state = State::EffectStarted {
                    cancel_requested: false,
                };
                true
            }
            State::EffectStarted { .. } => true,
            State::Terminal => false,
        }
    }

    /// Return whether cancellation arrived after effect start.
    pub(crate) fn effect_cancel_requested(&self) -> bool {
        matches!(
            *self
                .entry
                .state
                .lock()
                .expect("tool lifecycle state poisoned"),
            State::EffectStarted {
                cancel_requested: true
            }
        )
    }

    /// Mark the call terminal and remove its bounded registry entry.
    pub(crate) fn finish(&self) {
        *self
            .entry
            .state
            .lock()
            .expect("tool lifecycle state poisoned") = State::Terminal;
        self.entry.remove_from_registry();
    }
}

impl Entry {
    /// Publish only after winning the transition from BeforeEffect to Terminal.
    fn report_prevented(self: &Arc<Self>) {
        if self
            .tx
            .report_tool_terminal(Event::ToolCancelled(ToolCancelled {
                output: None,
                captured_output: None,
                presentation: Default::default(),
                call_id: self.call_id.clone(),
                tool_name: self.tool_name.clone(),
                tool_type: ToolType::Function,
                display: None,
            }))
            .is_ok()
        {
            self.remove_from_registry();
        }
    }

    /// Take and execute one deterministic test handoff without holding hook
    /// state.
    #[cfg(test)]
    fn pause_test_handoff(&self, point: TestHandoffPoint) {
        let handoff = {
            let mut hooks = self
                .hooks
                .lock()
                .expect("tool lifecycle test hooks poisoned");
            match point {
                TestHandoffPoint::AfterDequeue => hooks.after_dequeue.take(),
                TestHandoffPoint::BeforeWaitProgress => hooks.before_wait_progress.take(),
                TestHandoffPoint::AfterLock => hooks.after_lock.take(),
                TestHandoffPoint::BeforeActiveRegistration => {
                    hooks.before_active_registration.take()
                }
                TestHandoffPoint::BeforeLockWaiterRegistration => {
                    hooks.before_lock_waiter_registration.take()
                }
            }
        };
        if let Some(handoff) = handoff {
            handoff.reached.send(()).expect("handoff observer");
            handoff.resume.recv().expect("handoff resume");
        }
    }

    /// Remove this exact admission without deleting a reused call identifier.
    fn remove_from_registry(self: &Arc<Self>) {
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        let mut registry = registry
            .lock()
            .expect("tool lifecycle registry lock poisoned");
        if registry
            .get(&self.call_id)
            .is_some_and(|entry| Arc::ptr_eq(entry, self))
        {
            registry.remove(&self.call_id);
        }
    }
}

#[cfg(test)]
enum TestHandoffPoint {
    /// Scheduler removed the call from its queue.
    AfterDequeue,
    /// Automatic directory-lock acquisition returned a held guard.
    AfterLock,
    /// Effect start won but the active cancellation sender is not registered.
    BeforeActiveRegistration,
    /// Diagnostics ready, before the final progress admission check.
    BeforeWaitProgress,
    /// Lock acquisition has not registered a waiter.
    BeforeLockWaiterRegistration,
}
