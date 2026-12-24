//! Bounded blob I/O admission and completion delivery.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tau_client::RetryBackoff;
use tau_proto::{BlobError, BlobRequest, BlobResult, ConnectionId};
use tokio::sync::Semaphore;

use crate::blob_store::BlobStore;
use crate::compaction_recall::RecallFailure;
use crate::event::{HarnessCommand, HarnessEvent};
#[cfg(test)]
use crate::image_verification::ImageVerificationCut;
use crate::image_verification::{ImageVerificationCompleted, ImageVerificationRequest};

#[cfg(test)]
mod tests;

/// Includes queued work, in-flight filesystem work, and unconsumed completions.
const REQUEST_LIMIT: usize = 8;

/// Lazy harness-lifetime worker handle; all filesystem work stays off-loop.
pub(crate) struct BlobWorker {
    /// Bounded FIFO into the sole store owner.
    tx: mpsc::SyncSender<Job>,
    /// Permit counter spanning both request and completion queues.
    pending: Arc<AtomicUsize>,
    /// Revocable connection generations, not public digest authority.
    connections: HashMap<ConnectionId, Arc<AtomicBool>>,
}

/// Both work families share the same queue and outstanding-operation budget.
enum Job {
    /// Session-authorized durable trace projection and publication.
    Trace(Box<TraceJob>),
    /// Return the delayed trace to the harness for a live ownership check.
    RecheckTrace(Box<TraceJob>),
    /// Replay-derived compacted-prefix archive; no provider work.
    Recall(Box<crate::compaction_recall::RecallRequest>, Permit),
    /// Existing directed extension/UI transfer work.
    Blob(Box<BlobJob>),
    /// Internal prepared-image verification, never an extension pin operation.
    Image(Box<ImageJob>),
}

/// Retain the original authority and permit across Busy replies, never the
/// potentially large projected bytes.
pub(crate) struct TraceJob {
    /// Immutable selection and owner for reauthorization.
    pub(crate) request: crate::trace_export::Request,
    /// Admission stays charged even while the harness rechecks ownership.
    permit: Permit,
    /// One bounded delay schedule per export.
    retry: RetryBackoff,
}

impl TraceJob {
    /// Return to the original worker only. A retired or failed worker cannot
    /// transfer its permit to another generation.
    pub(crate) fn resume(
        self: Box<Self>,
        worker: Option<&BlobWorker>,
    ) -> Result<(), Box<crate::trace_export::Completed>> {
        let job = if let Some(worker) = worker.filter(|w| Arc::ptr_eq(&w.pending, &self.permit.0)) {
            match worker.tx.try_send(Job::Trace(self)) {
                Ok(()) => return Ok(()),
                Err(
                    mpsc::TrySendError::Full(Job::Trace(job))
                    | mpsc::TrySendError::Disconnected(Job::Trace(job)),
                ) => job,
                Err(_) => unreachable!("only sent a trace"),
            }
        } else {
            self
        };
        Err(Box::new(crate::trace_export::Completed {
            owner: job.request.owner,
            args: job.request.args,
            result: Err(BlobError::Unavailable),
            _permit: job.permit,
        }))
    }
}

/// The worker must remain available for Close and disconnect while tools
/// wait for storage locks. Leave at least one slot outside the delayed set.
#[derive(Default)]
struct Delayed {
    /// At most REQUEST_LIMIT - 1 items; a linear minimum is sufficient.
    jobs: Vec<(Instant, Job)>,
}

impl Delayed {
    fn next_retry(&self, retry: &mut RetryBackoff) -> Option<Instant> {
        if self.jobs.len() >= REQUEST_LIMIT - 1 {
            return None;
        }
        Some(Instant::now() + retry.next_delay()?)
    }

    fn receive(&mut self, rx: &mpsc::Receiver<Job>) -> Result<Job, mpsc::RecvTimeoutError> {
        let mut timeout = Duration::from_millis(250);
        if let Some((index, (at, _))) = self.jobs.iter().enumerate().min_by_key(|(_, (at, _))| *at)
        {
            let remaining = at.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(self.jobs.swap_remove(index).1);
            }
            timeout = timeout.min(remaining);
        }
        rx.recv_timeout(timeout)
    }
}

/// Directed request and its captured admission authority.
struct BlobJob {
    /// Configured instance plus exact session, derived by the harness.
    owner: String,
    /// Connection generation that submitted the request.
    connection: ConnectionId,
    /// Revoked at disconnect even while filesystem work is running.
    alive: Arc<AtomicBool>,
    /// Typed bounded request; bytes remain private.
    request: BlobRequest,
    /// A network request can only be issued in the initial state.
    route: Route,
    /// Keeps completion delivery within the same finite admission bound.
    permit: Permit,
}

enum Route {
    /// Local-only operation.
    Local,
    /// Check local first; offload only a confirmed Open or Stat miss.
    Initial(
        crate::sharing::Client,
        mpsc::SyncSender<Job>,
        tau_proto::BlobKey,
        bool,
    ),
    /// Recheck once; the fallback applies only to a complete local miss.
    Returned(tau_proto::BlobKey, bool, BlobError),
}

impl BlobJob {
    /// Retain the admission permit across a single offloaded lookup.
    fn run(
        mut self: Box<Self>,
        store: &mut BlobStore,
        slots: &Arc<Semaphore>,
    ) -> Option<Box<BlobCompleted>> {
        let result = match std::mem::replace(&mut self.route, Route::Local) {
            Route::Returned(key, open, fallback) => {
                match store.lookup(self.connection.as_str(), key, open) {
                    Err(BlobError::NotFound) => Err(fallback),
                    result => result,
                }
            }
            Route::Initial(client, tx, key, open) => {
                let result = store.lookup(self.connection.as_str(), key.clone(), open);
                if matches!(result, Err(BlobError::NotFound))
                    && let Ok(slot) = slots.clone().try_acquire_owned()
                {
                    // The retained permit guarantees a free FIFO slot on
                    // return.
                    client.runtime.clone().spawn(async move {
                        let fallback = match client.fetch(&key, &self.alive).await {
                            Ok(true) => BlobError::Unavailable,
                            Ok(false) if open => BlobError::NotFound,
                            Ok(false) => BlobError::Unavailable,
                            Err(error) => error,
                        };
                        self.route = Route::Returned(key, open, fallback);
                        drop(slot);
                        let _ = tx.try_send(Job::Blob(self));
                    });
                    return None;
                }
                result.map_err(|error| {
                    if error == BlobError::NotFound {
                        BlobError::Busy
                    } else {
                        error
                    }
                })
            }
            Route::Local => match self.request.op {
                tau_proto::BlobOp::List { prefix, limit } => {
                    store.list(&prefix, limit, || self.alive.load(Ordering::Acquire))
                }
                op => store.execute(&self.owner, self.connection.as_str(), op, unix_now()),
            },
        };
        Some(Box::new(BlobCompleted {
            connection: self.connection,
            result: BlobResult {
                request_id: self.request.request_id,
                result,
            },
            _permit: self.permit,
        }))
    }
}

/// One internal verification job whose physical guard never leaves the worker.
struct ImageJob {
    /// Exact tool result and its captured runtime/lease ownership.
    request: ImageVerificationRequest,
    /// Shared across verification attempts for this terminal.
    retry: RetryBackoff,
    /// Revoked independently when this configured connection disconnects.
    alive: Arc<AtomicBool>,
    /// Shared permit retained through completion consumption.
    permit: Permit,
}

#[cfg(test)]
type ImageHook = Arc<dyn Fn(ImageVerificationCut) + Send + Sync>;

/// Admission remains charged until the central loop consumes its completion.
pub(crate) struct Permit(
    /// Shared count decremented when this request or completion leaves custody.
    Arc<AtomicUsize>,
);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Private non-event completion delivered through the existing runtime channel.
pub(crate) struct BlobCompleted {
    /// Exact connection generation to receive the response.
    pub(crate) connection: ConnectionId,
    /// Transfer response, never a canonical event.
    pub(crate) result: BlobResult,
    /// Request budget retained until completion routing finishes.
    pub(crate) _permit: Permit,
}

impl BlobWorker {
    /// Starts one worker without opening or inspecting the persistent root.
    #[cfg(test)]
    pub(crate) fn start(
        root: &Path,
        completion: mpsc::Sender<HarnessEvent>,
    ) -> Result<Self, BlobError> {
        Self::start_inner(
            root,
            completion,
            tau_proto::BlobLimits::default().stored_bytes,
            None,
            #[cfg(test)]
            None,
        )
    }

    /// Installs deterministic physical-I/O cuts without affecting production.
    #[cfg(test)]
    pub(crate) fn start_with_image_hook(
        root: &Path,
        completion: mpsc::Sender<HarnessEvent>,
        hook: ImageHook,
    ) -> Result<Self, BlobError> {
        Self::start_inner(
            root,
            completion,
            tau_proto::BlobLimits::default().stored_bytes,
            None,
            Some(hook),
        )
    }

    /// Starts a worker with the accepted harness original-byte policy.
    pub(crate) fn start_with_limit(
        root: &Path,
        completion: mpsc::Sender<HarnessEvent>,
        max_bytes: tau_proto::BlobSize,
        socket: Option<std::path::PathBuf>,
    ) -> Result<Self, BlobError> {
        Self::start_inner(
            root,
            completion,
            max_bytes,
            socket,
            #[cfg(test)]
            None,
        )
    }

    fn start_inner(
        root: &Path,
        completion: mpsc::Sender<HarnessEvent>,
        max_bytes: tau_proto::BlobSize,
        socket: Option<std::path::PathBuf>,
        #[cfg(test)] image_hook: Option<ImageHook>,
    ) -> Result<Self, BlobError> {
        let mut store = BlobStore::new(root);
        store.set_max_bytes(max_bytes);
        if let Some(socket) = socket {
            store.forward(socket);
        }
        let (tx, rx) = mpsc::sync_channel::<Job>(REQUEST_LIMIT);
        thread::Builder::new()
            .name("tau-blobs".to_owned())
            .spawn(move || {
                let mut delayed = Delayed::default();
                let remote_slots = Arc::new(Semaphore::new(2));
                let mut connections = HashMap::<ConnectionId, Arc<AtomicBool>>::new();
                loop {
                    connections.retain(|connection, alive| {
                        if alive.load(Ordering::Acquire) {
                            true
                        } else {
                            store.disconnect(connection.as_str());
                            false
                        }
                    });
                    store.expire(Instant::now());
                    let job = match delayed.receive(&rx) {
                        Ok(job) => job,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    let command = match job {
                        Job::RecheckTrace(job) => HarnessCommand::RetryTrace(job),
                        Job::Trace(mut job) => {
                            let result =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    job.request.run(&mut store)
                                }))
                                .unwrap_or(Err(BlobError::Unavailable));
                            // Busy precedes publication and put_original has
                            // released staging. Never repeat an uncertain put.
                            if matches!(result, Err(BlobError::Busy))
                                && let Some(at) = delayed.next_retry(&mut job.retry)
                            {
                                delayed.jobs.push((at, Job::RecheckTrace(job)));
                                continue;
                            }
                            let TraceJob {
                                request, permit, ..
                            } = *job;
                            HarnessCommand::TraceCompleted(Box::new(
                                crate::trace_export::Completed {
                                    owner: request.owner,
                                    args: request.args,
                                    result,
                                    _permit: permit,
                                },
                            ))
                        }
                        Job::Recall(request, permit) => {
                            let result =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    request.run(&mut store)
                                }))
                                .unwrap_or(Err(RecallFailure::Unavailable));
                            HarnessCommand::RecallCompleted(Box::new(
                                crate::compaction_recall::RecallCompleted {
                                    agent_id: request.agent_id,
                                    boundary: request.boundary,
                                    live: request.live,
                                    result,
                                    _permit: permit,
                                },
                            ))
                        }
                        Job::Blob(job) => {
                            if !job.alive.load(Ordering::Acquire) {
                                store.disconnect(job.connection.as_str());
                                continue;
                            }
                            connections.insert(job.connection.clone(), Arc::clone(&job.alive));
                            let Some(completed) = job.run(&mut store, &remote_slots) else {
                                continue;
                            };
                            HarnessCommand::BlobCompleted(completed)
                        }
                        Job::Image(mut job) => {
                            connections.insert(
                                job.request.owner.connection.clone(),
                                Arc::clone(&job.alive),
                            );
                            // A decoder panic must unwind scoped lock custody
                            // and fail this call, not lose the
                            // worker/completion.
                            let outcome =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    job.request.verify(&store, &job.alive, |cut| {
                                        #[cfg(test)]
                                        if let Some(hook) = &image_hook {
                                            hook(cut);
                                        }
                                        #[cfg(not(test))]
                                        let _ = cut;
                                    })
                                }))
                                .unwrap_or(Err(BlobError::Io));
                            if matches!(outcome, Err(BlobError::Busy))
                                && matches!(
                                    job.request.terminal,
                                    crate::image_verification::ImageVerificationTerminal::Tool(_)
                                )
                                && let Some(at) = delayed.next_retry(&mut job.retry)
                            {
                                #[cfg(test)]
                                if let Some(hook) = &image_hook {
                                    hook(ImageVerificationCut::Retry);
                                }
                                delayed.jobs.push((at, Job::Image(job)));
                                continue;
                            }
                            HarnessCommand::ImageVerificationCompleted(Box::new(
                                ImageVerificationCompleted {
                                    request: job.request,
                                    outcome,
                                    _permit: job.permit,
                                },
                            ))
                        }
                    };
                    // Cancellation/disconnect may race a committed publication.
                    // Never roll back a shared object or conservative root.
                    if completion.send(HarnessEvent::Command(command)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|_| BlobError::Io)?;
        Ok(Self {
            tx,
            pending: Arc::new(AtomicUsize::new(0)),
            connections: HashMap::new(),
        })
    }

    /// Rejects overload immediately; accepted bytes and completion stay
    /// bounded.
    #[cfg(test)]
    pub(crate) fn submit(
        &mut self,
        owner: String,
        connection: ConnectionId,
        request: BlobRequest,
    ) -> Result<(), BlobError> {
        self.submit_live(owner, connection, request, None)
    }

    /// Only admitted live UI and configured extension reads can use a lease.
    pub(crate) fn submit_live(
        &mut self,
        owner: String,
        connection: ConnectionId,
        request: BlobRequest,
        client: Option<crate::sharing::Client>,
    ) -> Result<(), BlobError> {
        let permit = self.reserve()?;
        let route = match (client, &request.op) {
            (Some(c), tau_proto::BlobOp::Open { key }) => {
                Route::Initial(c, self.tx.clone(), key.clone(), true)
            }
            (Some(c), tau_proto::BlobOp::Stat { key }) => {
                Route::Initial(c, self.tx.clone(), key.clone(), false)
            }
            _ => Route::Local,
        };
        let alive = self.connection_live(&connection);
        self.tx
            .try_send(Job::Blob(Box::new(BlobJob {
                owner,
                connection,
                alive,
                request,
                route,
                permit,
            })))
            .map_err(|_| BlobError::Busy)
    }

    /// Admits internal verification under the same eight-operation limit as
    /// RPC.
    pub(crate) fn submit_image(
        &mut self,
        request: ImageVerificationRequest,
    ) -> Result<(), BlobError> {
        request.validate_shape()?;
        let permit = self.reserve()?;
        let alive = self.connection_live(&request.owner.connection);
        self.tx
            .try_send(Job::Image(Box::new(ImageJob {
                request,
                retry: RetryBackoff::default(),
                alive,
                permit,
            })))
            .map_err(|_| BlobError::Busy)
    }

    /// Admit one scoped trace within the existing bounded work budget.
    pub(crate) fn submit_trace(
        &self,
        request: crate::trace_export::Request,
    ) -> Result<(), BlobError> {
        let permit = self.reserve()?;
        self.tx
            .try_send(Job::Trace(Box::new(TraceJob {
                request,
                permit,
                retry: RetryBackoff::default(),
            })))
            .map_err(|_| BlobError::Busy)
    }

    /// Charges queued, active and unconsumed work uniformly.
    pub(crate) fn submit_recall(
        &mut self,
        request: crate::compaction_recall::RecallRequest,
    ) -> Result<(), BlobError> {
        let permit = self.reserve()?;
        self.tx
            .try_send(Job::Recall(Box::new(request), permit))
            .map_err(|_| BlobError::Busy)
    }

    /// Charges queued, active and unconsumed work uniformly.
    fn reserve(&self) -> Result<Permit, BlobError> {
        self.pending
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < REQUEST_LIMIT).then_some(count + 1)
            })
            .map_err(|_| BlobError::Busy)?;
        Ok(Permit(Arc::clone(&self.pending)))
    }

    /// Shares one revocation token with every operation on this connection.
    fn connection_live(&mut self, connection: &ConnectionId) -> Arc<AtomicBool> {
        Arc::clone(
            self.connections
                .entry(connection.clone())
                .or_insert_with(|| Arc::new(AtomicBool::new(true))),
        )
    }
    /// Revokes unfinished transfer authority immediately without waiting for
    /// I/O.
    pub(crate) fn disconnect(&mut self, connection: &ConnectionId) {
        if let Some(alive) = self.connections.remove(connection) {
            alive.store(false, Ordering::Release);
        }
    }
}

impl Drop for BlobWorker {
    fn drop(&mut self) {
        for alive in self.connections.values() {
            alive.store(false, Ordering::Release);
        }
    }
}

/// Wall-clock seconds used for blob age and startup maintenance.
pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
