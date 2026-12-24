//! Bounded priority scheduler for ext-shell work.
//!
//! The protocol reader must never block on worker capacity: it enqueues owned
//! work here, and this scheduler runs it on a fixed set of native worker
//! threads. Bounded queues provide backpressure without spawning unbounded
//! waiter threads or rejecting ordinary short bursts while workers are busy.

#[cfg(test)]
mod tests;
use std::collections::VecDeque;
#[cfg(test)]
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::Instant;

use tau_proto::{AgentId, ToolCallId};
use tracing::warn;

/// Default aggregate cap for approximated queued argument bytes.
pub(crate) const DEFAULT_QUEUED_BYTES_LIMIT: usize = 1024 * 1024;

/// Queue lane used to pick the next runnable ext-shell work item.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WorkPriority {
    /// Control work that must not be starved by model tool bursts.
    Control,
    /// User-initiated shell work from `!` / `!!`.
    User,
    /// Read-only or otherwise cheap model-visible tools.
    Cheap,
    /// Mutating tools and model shell commands.
    Bulk,
}

/// Error returned when bounded scheduler queues cannot admit more work.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct EnqueueError {
    /// Human-readable reason suitable for a tool error.
    pub(crate) message: String,
}

/// Metadata needed to cancel queued work before it starts.
pub(crate) struct WorkMeta {
    /// Tool call id, when this work corresponds to a model tool invocation.
    pub(crate) call_id: Option<ToolCallId>,
    /// Owner agent used for lifecycle cleanup.
    pub(crate) agent_id: Option<AgentId>,
    /// Approximate queued argument byte cost for bounded memory accounting.
    pub(crate) queued_bytes: usize,
}

struct WorkItem {
    meta: WorkMeta,
    job: QueuedJob,
}

type Job = Box<dyn FnOnce(Option<Continuation>) + Send + 'static>;

struct Runnable {
    job: Job,
    retain_slot: bool,
}

enum QueuedJob {
    Ready(Option<Job>),
    Waiting {
        /// Maximum time this item may remain blocked on its resource.
        deadline: Instant,
        /// Nonblocking acquisition; `true` also allows dispatch on expiry.
        try_start: Box<dyn FnMut(bool) -> Option<Runnable> + Send>,
    },
}

/// Tunable hard bounds for scheduler queues and workers.
#[derive(Clone, Debug)]
pub(crate) struct SchedulerConfig {
    /// Maximum number of queued items and reserved continuations across lanes.
    pub(crate) total_limit: usize,
    /// Maximum queued control-lane items such as non-update `dir_lock` calls.
    pub(crate) control_limit: usize,
    /// Maximum queued user-shell items from `!` / `!!`.
    pub(crate) user_limit: usize,
    /// Maximum queued cheap/read-only tool items and reserved continuations.
    pub(crate) cheap_limit: usize,
    /// Maximum queued bulk model work, including mutating tools and model
    /// shells.
    pub(crate) bulk_limit: usize,
    /// Approximate aggregate byte budget for queued call arguments.
    pub(crate) queued_bytes_limit: usize,
    /// Dedicated workers that only run control-lane work.
    pub(crate) control_workers: usize,
    /// Dedicated workers that run control or user-shell work.
    pub(crate) user_workers: usize,
    /// Dedicated workers that run control, user, or cheap/read-only work.
    pub(crate) cheap_workers: usize,
    /// General workers that can run any scheduler lane, including bulk work.
    pub(crate) general_workers: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            total_limit: 64,
            control_limit: 16,
            user_limit: 16,
            cheap_limit: 32,
            bulk_limit: 32,
            queued_bytes_limit: DEFAULT_QUEUED_BYTES_LIMIT,
            control_workers: 1,
            user_workers: 2,
            cheap_workers: 3,
            general_workers: 10,
        }
    }
}

/// Fixed-worker bounded priority scheduler for ext-shell work.
///
/// Dropping the scheduler is a shutdown boundary: queued work is discarded,
/// workers are woken, and already-running worker jobs are joined before `Drop`
/// returns. Callers that own blocking resources used by worker jobs must cancel
/// those resources before dropping the scheduler.
pub(crate) struct WorkScheduler {
    inner: Arc<Inner>,
    worker_handles: Vec<JoinHandle<()>>,
}

/// Wake eligible workers when an external resource becomes available.
#[derive(Clone)]
pub(crate) struct EligibilityWake(Weak<Inner>);

impl EligibilityWake {
    /// Recheck queued work after releasing the resource's own lock.
    pub(crate) fn wake(&self) {
        if let Some(inner) = self.0.upgrade() {
            // Pair with the check under the scheduler lock so a release
            // between the eligibility check and Condvar::wait isn't lost.
            let _state = inner.state.lock().expect("scheduler state poisoned");
            inner.changed.notify_all();
        }
    }
}

/// A dequeued cheap job's place in the queue, kept for its local continuation.
pub(crate) struct Continuation {
    /// Weak so a reserved slot never keeps the scheduler alive.
    inner: Weak<Inner>,
    /// False after the original slot has been exchanged for queued work.
    held: bool,
}

impl Continuation {
    /// Resume using the held slot, with no new arguments to charge.
    pub(crate) fn enqueue(
        mut self,
        call_id: ToolCallId,
        agent_id: AgentId,
        job: impl FnOnce() + Send + 'static,
    ) -> Result<(), EnqueueError> {
        let stopped = || EnqueueError {
            message: "shell scheduler is shut down".to_owned(),
        };
        let inner = self.inner.upgrade().ok_or_else(stopped)?;
        let mut state = inner.state.lock().expect("scheduler state poisoned");
        state.cheap_continuations -= 1;
        self.held = false;
        if state.shutdown {
            return Err(stopped());
        }
        state.cheap.push_back(WorkItem {
            meta: WorkMeta {
                call_id: Some(call_id),
                agent_id: Some(agent_id),
                queued_bytes: 0,
            },
            job: QueuedJob::Ready(Some(Box::new(move |_| job()))),
        });
        inner.changed.notify_all();
        Ok(())
    }
}

impl Drop for Continuation {
    fn drop(&mut self) {
        if self.held
            && let Some(inner) = self.inner.upgrade()
        {
            inner
                .state
                .lock()
                .expect("scheduler state poisoned")
                .cheap_continuations -= 1;
        }
    }
}

struct Inner {
    state: Mutex<State>,
    changed: Condvar,
    config: SchedulerConfig,
}

#[derive(Default)]
struct State {
    control: VecDeque<WorkItem>,
    user: VecDeque<WorkItem>,
    cheap: VecDeque<WorkItem>,
    bulk: VecDeque<WorkItem>,
    /// Cheap and total slots already owned by in-flight continuations.
    cheap_continuations: usize,
    queued_bytes: usize,
    shutdown: bool,
}

#[derive(Clone, Copy)]
enum WorkerKind {
    Control,
    User,
    Cheap,
    General,
}

impl WorkScheduler {
    /// Create a scheduler and spawn its bounded worker set.
    pub(crate) fn new(config: SchedulerConfig) -> Self {
        let mut scheduler = Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State::default()),
                changed: Condvar::new(),
                config,
            }),
            worker_handles: Vec::new(),
        };
        scheduler.spawn_workers();
        scheduler
    }

    /// Return the configured aggregate queued argument byte budget.
    pub(crate) fn queued_bytes_limit(&self) -> usize {
        self.inner.config.queued_bytes_limit
    }

    /// Enqueue work or return a bounded-backpressure error.
    pub(crate) fn enqueue(
        &self,
        priority: WorkPriority,
        meta: WorkMeta,
        job: impl FnOnce() + Send + 'static,
    ) -> Result<(), EnqueueError> {
        self.enqueue_job(
            priority,
            meta,
            QueuedJob::Ready(Some(Box::new(move |_| job()))),
        )
    }

    /// Queue cheap work that needs a prerequisite before occupying a worker.
    /// If requested, successful admission retains its slot for a continuation.
    /// The acquisition probe runs under the scheduler lock and must never
    /// call back into the scheduler.
    pub(crate) fn enqueue_when_ready<T: Send + 'static>(
        &self,
        meta: WorkMeta,
        deadline: Instant,
        retain_slot: bool,
        mut try_acquire: impl FnMut() -> Option<T> + Send + 'static,
        job: impl FnOnce(Option<T>, Option<Continuation>) + Send + 'static,
    ) -> Result<(), EnqueueError> {
        let mut job = Some(job);
        self.enqueue_job(
            WorkPriority::Cheap,
            meta,
            QueuedJob::Waiting {
                deadline,
                try_start: Box::new(move |expired| {
                    let resource = try_acquire();
                    if resource.is_none() && !expired {
                        return None;
                    }
                    let job = job.take().expect("queued job is started once");
                    Some(Runnable {
                        retain_slot: retain_slot && resource.is_some(),
                        job: Box::new(move |continuation| job(resource, continuation)),
                    })
                }),
            },
        )
    }

    /// Return a handle used by resource owners to announce changes.
    pub(crate) fn eligibility_wake(&self) -> EligibilityWake {
        EligibilityWake(Arc::downgrade(&self.inner))
    }

    fn enqueue_job(
        &self,
        priority: WorkPriority,
        meta: WorkMeta,
        job: QueuedJob,
    ) -> Result<(), EnqueueError> {
        let mut state = self.inner.state.lock().expect("scheduler state poisoned");
        let config = &self.inner.config;
        let lane_len = state.lane(priority).len()
            + if priority == WorkPriority::Cheap {
                state.cheap_continuations
            } else {
                0
            };
        let lane_limit = match priority {
            WorkPriority::Control => config.control_limit,
            WorkPriority::User => config.user_limit,
            WorkPriority::Cheap => config.cheap_limit,
            WorkPriority::Bulk => config.bulk_limit,
        };
        if config.total_limit <= state.total_len() + state.cheap_continuations {
            return Err(EnqueueError {
                message: format!(
                    "too many queued shell tool calls; queue limit is {}",
                    config.total_limit
                ),
            });
        }
        if lane_limit <= lane_len {
            return Err(EnqueueError {
                message: format!(
                    "too many queued {:?} shell tool calls; queue limit is {lane_limit}",
                    priority
                ),
            });
        }
        if config.queued_bytes_limit < state.queued_bytes.saturating_add(meta.queued_bytes) {
            return Err(EnqueueError {
                message: format!(
                    "queued shell tool arguments exceed {} byte limit",
                    config.queued_bytes_limit
                ),
            });
        }

        state.queued_bytes = state.queued_bytes.saturating_add(meta.queued_bytes);
        state.lane_mut(priority).push_back(WorkItem { meta, job });
        self.inner.changed.notify_all();
        Ok(())
    }

    /// Cancel queued work before it starts, returning true if a queued call was
    /// removed.
    pub(crate) fn cancel_queued_call(&self, call_id: &ToolCallId) -> bool {
        let mut state = self.inner.state.lock().expect("scheduler state poisoned");
        let Some(item) = state.remove_call(call_id) else {
            return false;
        };
        drop(state);
        drop(item);
        true
    }

    /// Remove queued work for an unloaded/finished agent.
    pub(crate) fn cancel_agent(&self, agent_id: &AgentId) -> usize {
        let removed = self
            .inner
            .state
            .lock()
            .expect("scheduler state poisoned")
            .remove_agent(agent_id);
        // Jobs may hold resources whose release wakes this scheduler.
        removed.len()
    }

    /// Remove all queued work for session shutdown/disconnect cleanup.
    pub(crate) fn cancel_all_queued(&self) -> usize {
        let removed = self
            .inner
            .state
            .lock()
            .expect("scheduler state poisoned")
            .take_queues();
        removed.total_len()
    }

    fn spawn_workers(&mut self) {
        let config = self.inner.config.clone();
        for _ in 0..config.control_workers {
            self.spawn_worker(WorkerKind::Control);
        }
        for _ in 0..config.user_workers {
            self.spawn_worker(WorkerKind::User);
        }
        for _ in 0..config.cheap_workers {
            self.spawn_worker(WorkerKind::Cheap);
        }
        for _ in 0..config.general_workers {
            self.spawn_worker(WorkerKind::General);
        }
    }

    fn spawn_worker(&mut self, kind: WorkerKind) {
        let inner = Arc::clone(&self.inner);
        let handle = std::thread::spawn(move || worker_loop(inner, kind));
        self.worker_handles.push(handle);
    }
}

impl Drop for WorkScheduler {
    fn drop(&mut self) {
        let queued = {
            let mut state = self.inner.state.lock().expect("scheduler state poisoned");
            state.shutdown = true;
            self.inner.changed.notify_all();
            state.take_queues()
        };
        drop(queued);
        let handles = std::mem::take(&mut self.worker_handles);
        for handle in handles {
            if handle.join().is_err() {
                warn!("scheduler worker panicked during shutdown");
            }
        }
    }
}

impl State {
    fn total_len(&self) -> usize {
        self.control.len() + self.user.len() + self.cheap.len() + self.bulk.len()
    }

    fn lane(&self, priority: WorkPriority) -> &VecDeque<WorkItem> {
        match priority {
            WorkPriority::Control => &self.control,
            WorkPriority::User => &self.user,
            WorkPriority::Cheap => &self.cheap,
            WorkPriority::Bulk => &self.bulk,
        }
    }

    fn lane_mut(&mut self, priority: WorkPriority) -> &mut VecDeque<WorkItem> {
        match priority {
            WorkPriority::Control => &mut self.control,
            WorkPriority::User => &mut self.user,
            WorkPriority::Cheap => &mut self.cheap,
            WorkPriority::Bulk => &mut self.bulk,
        }
    }

    fn pop_for(
        &mut self,
        kind: WorkerKind,
        next_deadline: &mut Option<Instant>,
    ) -> Option<(WorkItem, Runnable)> {
        let priorities: &[_] = match kind {
            WorkerKind::Control => &[WorkPriority::Control],
            WorkerKind::User => &[WorkPriority::Control, WorkPriority::User],
            WorkerKind::Cheap => &[
                WorkPriority::Control,
                WorkPriority::User,
                WorkPriority::Cheap,
            ],
            WorkerKind::General => &[
                WorkPriority::Control,
                WorkPriority::User,
                WorkPriority::Cheap,
                WorkPriority::Bulk,
            ],
        };
        self.pop_priority(priorities, Instant::now(), next_deadline)
    }

    fn pop_priority(
        &mut self,
        priorities: &[WorkPriority],
        now: Instant,
        next_deadline: &mut Option<Instant>,
    ) -> Option<(WorkItem, Runnable)> {
        for priority in priorities {
            let lane = self.lane_mut(*priority);
            let ready = lane.iter_mut().enumerate().find_map(|(index, item)| {
                item.job
                    .try_start(now, next_deadline)
                    .map(|job| (index, job))
            });
            if let Some((index, job)) = ready {
                let item = lane.remove(index).expect("ready item exists");
                self.queued_bytes = self.queued_bytes.saturating_sub(item.meta.queued_bytes);
                return Some((item, job));
            }
        }
        None
    }

    fn remove_call(&mut self, call_id: &ToolCallId) -> Option<WorkItem> {
        for priority in [
            WorkPriority::Control,
            WorkPriority::User,
            WorkPriority::Cheap,
            WorkPriority::Bulk,
        ] {
            let lane = self.lane_mut(priority);
            if let Some(pos) = lane
                .iter()
                .position(|item| item.meta.call_id.as_ref() == Some(call_id))
            {
                let item = lane.remove(pos).expect("position exists");
                self.queued_bytes = self.queued_bytes.saturating_sub(item.meta.queued_bytes);
                return Some(item);
            }
        }
        None
    }

    fn remove_agent(&mut self, agent_id: &AgentId) -> Vec<WorkItem> {
        let mut removed = Vec::new();
        let mut removed_bytes = 0usize;
        for priority in [
            WorkPriority::Control,
            WorkPriority::User,
            WorkPriority::Cheap,
            WorkPriority::Bulk,
        ] {
            let lane = self.lane_mut(priority);
            let mut kept = VecDeque::new();
            while let Some(item) = lane.pop_front() {
                if item.meta.agent_id.as_ref() == Some(agent_id) {
                    removed_bytes = removed_bytes.saturating_add(item.meta.queued_bytes);
                    removed.push(item);
                } else {
                    kept.push_back(item);
                }
            }
            *lane = kept;
        }
        self.queued_bytes = self.queued_bytes.saturating_sub(removed_bytes);
        removed
    }

    fn take_queues(&mut self) -> Self {
        Self {
            control: std::mem::take(&mut self.control),
            user: std::mem::take(&mut self.user),
            cheap: std::mem::take(&mut self.cheap),
            bulk: std::mem::take(&mut self.bulk),
            queued_bytes: std::mem::take(&mut self.queued_bytes),
            ..Self::default()
        }
    }
}

impl QueuedJob {
    fn try_start(&mut self, now: Instant, next_deadline: &mut Option<Instant>) -> Option<Runnable> {
        match self {
            Self::Ready(job) => job.take().map(|job| Runnable {
                job,
                retain_slot: false,
            }),
            Self::Waiting {
                deadline,
                try_start,
            } => {
                let job = try_start(*deadline <= now);
                if job.is_none() {
                    *next_deadline =
                        Some(next_deadline.map_or(*deadline, |next| next.min(*deadline)));
                }
                job
            }
        }
    }
}

fn worker_loop(inner: Arc<Inner>, kind: WorkerKind) {
    loop {
        let (item, job, continuation) = {
            let mut state = inner.state.lock().expect("scheduler state poisoned");
            loop {
                if state.shutdown {
                    return;
                }
                let mut next_deadline = None;
                if let Some((item, runnable)) = state.pop_for(kind, &mut next_deadline) {
                    let continuation = runnable.retain_slot.then(|| {
                        state.cheap_continuations += 1;
                        Continuation {
                            inner: Arc::downgrade(&inner),
                            held: true,
                        }
                    });
                    break (item, runnable.job, continuation);
                }
                state = match next_deadline {
                    Some(deadline) => {
                        inner
                            .changed
                            .wait_timeout(state, deadline.saturating_duration_since(Instant::now()))
                            .expect("scheduler state poisoned")
                            .0
                    }
                    None => inner.changed.wait(state).expect("scheduler state poisoned"),
                };
            }
        };
        drop(item);
        job(continuation);
    }
}
