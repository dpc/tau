use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::time::{Duration, Instant};
use std::{io, thread};

/// Retires the worker when uninterrupted Rust or VM execution exceeds the
/// budget.
pub(super) struct Watchdog {
    /// Time allotted to each feed, summed over its active segments.
    timeout: Duration,
    /// Starts monitoring one segment with the time remaining for that feed.
    segments: SyncSender<(Duration, Receiver<()>)>,
}

impl Watchdog {
    /// Starts the worker's watchdog thread.
    pub(super) fn new(timeout: Duration) -> Self {
        let (segments, active) = sync_channel::<(Duration, Receiver<()>)>(0);
        thread::spawn(move || {
            for (remaining, done) in active {
                match done.recv_timeout(remaining) {
                    Ok(()) => {}
                    Err(RecvTimeoutError::Timeout) => std::process::exit(124),
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });
        Self { timeout, segments }
    }

    /// Creates a fresh feed budget, initially paused.
    pub(super) fn feed(&self) -> FeedBudget<'_> {
        FeedBudget {
            watch: self,
            remaining: self.timeout,
            active: None,
        }
    }
}

/// A cumulative compute deadline that excludes blocking frame I/O.
pub(super) struct FeedBudget<'a> {
    /// The worker's shared watchdog.
    watch: &'a Watchdog,
    /// Unspent duration after the last completed segment.
    remaining: Duration,
    /// The current segment's start and completion notification, when running.
    active: Option<(Instant, SyncSender<()>)>,
}

impl FeedBudget<'_> {
    /// Time spent computing across all segments, including the current one.
    pub(super) fn elapsed(&self) -> Duration {
        (self.watch.timeout - self.remaining)
            + self
                .active
                .as_ref()
                .map_or(Duration::ZERO, |(start, _)| start.elapsed())
    }

    /// Starts charging time against the remaining feed budget.
    pub(super) fn resume(&mut self) -> io::Result<()> {
        let (done, receiver) = sync_channel(1);
        let started = Instant::now();
        self.watch
            .segments
            .send((self.remaining, receiver))
            .map_err(|_| io::Error::other("exec watchdog exited"))?;
        self.active = Some((started, done));
        Ok(())
    }

    /// Charges elapsed time and pauses the watchdog before blocking on the
    /// parent.
    pub(super) fn pause(&mut self) -> io::Result<()> {
        let elapsed = self.elapsed();
        let (_, done) = self.active.take().expect("active feed segment");
        self.remaining = self.watch.timeout.saturating_sub(elapsed);
        if self.remaining.is_zero() {
            std::process::exit(124);
        }
        done.send(()).map_err(io::Error::other)
    }
}
