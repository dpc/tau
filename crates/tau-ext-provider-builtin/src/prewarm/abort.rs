//! Cooperative cancellation and callback joining for one prewarm worker.

use std::collections::HashMap;
#[cfg(test)]
use std::sync::TryLockError;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use tau_provider_codex::{TurnAbort, TurnAbortWaker};

/// Cancellation source owned by one supervised prewarm.
#[derive(Clone, Default)]
pub(crate) struct PrewarmAbort {
    /// Shared cancellation state and registered transport wake callbacks.
    inner: Arc<PrewarmAbortInner>,
}

#[derive(Default)]
/// Shared cancellation flag and callback registry for one prewarm worker.
struct PrewarmAbortInner {
    /// Fast authoritative cancellation flag.
    canceled: AtomicBool,
    /// Wakers registered by the current connect or response wait.
    wakers: Mutex<PrewarmWakers>,
    /// Notifies the test when guard drop encounters the held registry lock.
    #[cfg(test)]
    unregister_blocked: std::sync::OnceLock<mpsc::Sender<()>>,
}

impl PrewarmAbortInner {
    /// Acquires the registry for unregistering, joining callbacks in progress.
    fn lock_for_unregister(
        &self,
    ) -> std::sync::LockResult<std::sync::MutexGuard<'_, PrewarmWakers>> {
        #[cfg(test)]
        if let Some(observer) = self.unregister_blocked.get() {
            match self.wakers.try_lock() {
                Ok(wakers) => return Ok(wakers),
                Err(TryLockError::Poisoned(error)) => return Err(error),
                Err(TryLockError::WouldBlock) => {
                    let _ = observer.send(());
                }
            }
        }
        self.wakers.lock()
    }
}

#[derive(Default)]
/// Mutable callback registry protected by [`PrewarmAbortInner::wakers`].
struct PrewarmWakers {
    /// Monotonic registration identity.
    next_id: u64,
    /// Active callbacks removed when their guards drop.
    entries: HashMap<u64, Arc<dyn Fn() + Send + Sync + 'static>>,
}

impl PrewarmAbort {
    /// Cancels the work and wakes every currently registered transport wait.
    pub(crate) fn cancel(&self) {
        if let Ok(wakers) = self.inner.wakers.lock() {
            self.inner.canceled.store(true, Ordering::Release);
            // Callbacks only wake waits and never re-enter the registry.
            // Guard drop joins any callback already in progress.
            for waker in wakers.entries.values() {
                waker();
            }
        } else {
            self.inner.canceled.store(true, Ordering::Release);
        }
    }

    /// Observes contention on this worker's callback unregistration.
    #[cfg(test)]
    pub(super) fn observe_unregister_contention(&self) -> mpsc::Receiver<()> {
        let (send, receive) = mpsc::channel();
        self.inner
            .unregister_blocked
            .set(send)
            .expect("one observer");
        receive
    }
}

impl TurnAbort for PrewarmAbort {
    fn is_aborted(&mut self) -> bool {
        self.inner.canceled.load(Ordering::Acquire)
    }

    fn register_waker(
        &mut self,
        waker: Arc<dyn Fn() + Send + Sync + 'static>,
    ) -> Box<dyn TurnAbortWaker> {
        let id = if let Ok(mut wakers) = self.inner.wakers.lock() {
            let id = wakers.next_id;
            wakers.next_id = wakers.next_id.saturating_add(1);
            wakers.entries.insert(id, Arc::clone(&waker));
            id
        } else {
            waker();
            return Box::new(PrewarmAbortWaker::detached());
        };
        if self.inner.canceled.load(Ordering::Acquire) {
            waker();
        }
        Box::new(PrewarmAbortWaker {
            inner: Some(Arc::clone(&self.inner)),
            id,
        })
    }
}

/// Registration guard that prevents callbacks leaking into later socket turns.
struct PrewarmAbortWaker {
    /// Shared callback registry, absent after a poisoned registration failure.
    inner: Option<Arc<PrewarmAbortInner>>,
    /// Callback identity to unregister.
    id: u64,
}

impl PrewarmAbortWaker {
    /// Creates an inert guard for a failed registration.
    fn detached() -> Self {
        Self { inner: None, id: 0 }
    }
}

impl Drop for PrewarmAbortWaker {
    fn drop(&mut self) {
        let Some(inner) = &self.inner else {
            return;
        };
        if let Ok(mut wakers) = inner.lock_for_unregister() {
            wakers.entries.remove(&self.id);
        }
    }
}

impl TurnAbortWaker for PrewarmAbortWaker {}
