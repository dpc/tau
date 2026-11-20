//! A lossy tap of already-read text, never a second socket consumer. Each
//! selection starts a fresh binding window; nothing routes by the current or
//! last prompt alone. The worker has no socket or pool handle.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use tau_provider::debug_capture_writer::{ProviderDebugCapture, submit_provider_debug_capture};

use super::ResponseMode;
use crate::attempt_failure::DispatchCorrelation;
use crate::common::PromptPayload;

mod projection;
mod window;
pub(super) use window::Window;

const MAX_TEXT: usize = 64 * 1024;
const EVENT_TYPE: &str = "responsesapi.websocket_timing";
const TTL: Duration = Duration::from_secs(5);
// Includes producer reservations and the worker's pending/in-flight entries.
const MAX_CANDIDATES: usize = 32;

/// One raw or pending report. Reserve before copying. An excess caller
/// immediately rolls back its single tentative slot without spinning.
struct Permit(Arc<window::Registry>);

impl Permit {
    fn reserve(registry: &Arc<window::Registry>) -> Option<Self> {
        let slot = Self(Arc::clone(registry));
        (registry.candidates.fetch_add(1, Ordering::Relaxed) < MAX_CANDIDATES).then_some(slot)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.candidates.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Queue {
    /// Nonblocking admission to the bounded diagnostic worker.
    tx: mpsc::SyncSender<Candidate>,
    /// Shared capacity and binding registry for this one worker.
    registry: Arc<window::Registry>,
}

static QUEUE: OnceLock<Option<Queue>> = OnceLock::new();

/// Start at runtime construction, never on the reader or terminal path.
pub(crate) fn initialize() {
    QUEUE.get_or_init(|| spawn(submit_provider_debug_capture));
}

fn spawn(sink: impl FnMut(ProviderDebugCapture) + Send + 'static) -> Option<Queue> {
    let (tx, rx) = mpsc::sync_channel(MAX_CANDIDATES);
    thread::Builder::new()
        .name("tau-codex-timing".into())
        .spawn(move || worker(rx, sink))
        .ok()
        .map(|_| Queue {
            tx,
            registry: Arc::default(),
        })
}

/// Socket-local reader gate. No body or connection handle is retained here.
#[derive(Default)]
pub(super) struct Tap {
    /// Nonreusable dispatch key, or zero when inactive. The reader owns no
    /// binding.
    key: AtomicU64,
    /// Isolated worker for deterministic transport tests.
    #[cfg(test)]
    test_queue: OnceLock<Queue>,
}

impl Tap {
    /// Route only this socket's observations to an isolated worker for tests.
    #[cfg(test)]
    pub(super) fn install_test_worker(
        &self,
        sink: impl FnMut(ProviderDebugCapture) + Send + 'static,
    ) {
        assert!(
            self.test_queue
                .set(spawn(sink).expect("start timing worker"))
                .is_ok()
        );
    }

    fn queue(&self) -> Option<&Queue> {
        #[cfg(test)]
        if let Some(tx) = self.test_queue.get() {
            return Some(tx);
        }
        QUEUE.get()?.as_ref()
    }

    /// Revoke reader admission before any next request, eligible or not.
    pub(super) fn disable(&self, owner: &mut Option<Arc<Window>>) {
        self.key.store(0, Ordering::Release);
        *owner = None;
    }

    /// Select only normal inference with explicit durable capture permission.
    pub(super) fn select(
        &self,
        owner: &mut Option<Arc<Window>>,
        request: &PromptPayload<'_>,
        prompt: &str,
        mode: ResponseMode,
        correlation: Option<&DispatchCorrelation>,
    ) {
        self.disable(owner);
        if !request.debug_provider_requests || mode != ResponseMode::Ordinary {
            return;
        }
        let (Some(queue), Some(c)) = (self.queue(), correlation) else {
            return;
        };
        if let Some(window) = queue.registry.register(request, prompt, c) {
            self.key.store(window.key, Ordering::Release);
            *owner = Some(window);
        }
    }

    /// Offer a bounded independent copy, before forwarding the original text.
    pub(super) fn observe(&self, text: &str) {
        let key = self.key.load(Ordering::Acquire);
        if key == 0 || text.len() > MAX_TEXT || text.starts_with(r#"{"type":"response."#) {
            return;
        }
        // Fast rejection for common unescaped envelopes. The lexical check
        // handles escaped spellings, nesting and duplicate top-level keys.
        if !(text.contains(EVENT_TYPE) || text.contains('\\'))
            || !crate::decoded_event::has_raw_event_type(text, EVENT_TYPE)
        {
            return;
        }
        let Some(queue) = self.queue() else {
            return;
        };
        let Some(permit) = Permit::reserve(&queue.registry) else {
            return;
        };
        let _ = queue.tx.try_send(Candidate {
            key,
            permit,
            read: Instant::now(),
            text: text.into(),
        });
    }
}

fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

struct Candidate {
    /// Never keep a socket or superseded binding alive for telemetry.
    key: u64,
    /// Charge remains through delivery or pending expiry.
    permit: Permit,
    /// TTL origin independent of queue delay.
    read: Instant,
    /// Exact-size copy: a small slice of a large buffer cannot evade the cap.
    text: Box<str>,
}

struct Pending {
    /// Same reservation and destination until delivery or expiry.
    candidate: Candidate,
    /// Validated scalar projection, never a full provider event tree.
    report: projection::Metrics,
}

impl Pending {
    fn parse(mut candidate: Candidate) -> Option<Self> {
        if candidate.read.elapsed() >= TTL {
            return None;
        }
        let report = projection::parse(&candidate.text)?;
        candidate.text = Box::default();
        Some(Self { candidate, report })
    }

    /// Return true only if waiting for this exact owner to publish a terminal.
    fn unresolved(&self, sink: &mut impl FnMut(ProviderDebugCapture)) -> bool {
        if self.candidate.read.elapsed() >= TTL {
            return false;
        }
        let Some(window) = self.candidate.permit.0.lookup(self.candidate.key) else {
            return false;
        };
        let Some(id) = window.terminal_id.get() else {
            return true;
        };
        if id.as_ref() == self.report.response_id && window.admit_report() {
            sink(self.report.capture(&window));
        }
        false
    }
}

fn worker(rx: mpsc::Receiver<Candidate>, mut sink: impl FnMut(ProviderDebugCapture)) {
    let mut pending: Vec<Pending> = Vec::new();
    loop {
        // No periodic wakeups when idle. Only the private worker waits; the
        // terminal owner publishes a OnceLock and immediately returns.
        let received = if pending.is_empty() {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        } else {
            rx.recv_timeout(Duration::from_millis(25))
        };
        match received {
            Ok(candidate) => pending.extend(Pending::parse(candidate)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        pending.retain(|entry| entry.unresolved(&mut sink));
    }
}
