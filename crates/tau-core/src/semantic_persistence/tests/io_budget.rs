//! Measure cumulative logical worker I/O, including writes later rolled back.
//! These are backend operations, not syscall counts or device traffic.

use super::*;

/// Backend totals for one measurement window.
#[derive(Debug, Default)]
pub(super) struct Traffic {
    /// Logical write attempts, including injected faults.
    pub(super) writes: usize,
    /// Completed writes and known injected prefixes.
    written: usize,
    /// Completed backend reads, including journal boundary reads.
    reads: usize,
    /// Total returned bytes.
    read_bytes: usize,
    /// Requests to roll back or repair files.
    pub(super) truncates: usize,
    /// Journal synchronization requests.
    pub(super) data_syncs: usize,
    /// Full file or directory synchronization requests.
    pub(super) full_syncs: usize,
}

impl Traffic {
    /// Record one completed logical read.
    pub(super) fn read(&mut self, len: usize) {
        self.reads += 1;
        self.read_bytes += len;
    }
}

impl WriteFaultBackend {
    /// Access this fixture’s counters across the worker and test threads.
    pub(super) fn traffic(&self) -> std::sync::MutexGuard<'_, Traffic> {
        self.io.lock().expect("traffic")
    }

    /// Include injected partial transfers even when the worker rolls back.
    pub(super) fn transfer(&self, file: &File, bytes: &[u8]) -> io::Result<()> {
        FilesystemBackend.write_all(file, bytes)?;
        self.traffic().written += bytes.len();
        Ok(())
    }
}

fn message(body: String) -> tau_proto::Event {
    use tau_proto::{MessageAgentTarget, MessageDelivered, MessageFactId, MessageParty};
    tau_proto::Event::MessageDelivered(MessageDelivered::new(
        tau_proto::MessagePublisherId::parse("bridge-main").expect("publisher"),
        MessageAgentTarget::new("missing-agent"),
        MessageFactId::new("message-1"),
        MessageParty {
            stable_id: "sender-1".to_owned(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        body,
    ))
}

/// A large fallback message followed by tiny events must cost only the new
/// frames. Measuring EOF alone would miss a truncate-and-refill loop.
#[test]
fn session_append_io_budget_after_late_write_failures() {
    const PREFIX: usize = 256 * 1024;
    const N: usize = 16;
    let root = tempfile::tempdir().expect("root");
    let backend = Arc::new(WriteFaultBackend::new());
    let owner = Arc::new(
        SemanticPersistenceOwner::with_test_backend(
            PersistenceCapacity::default(),
            backend.clone(),
        )
        .expect("owner"),
    );
    let mut store = SessionStore::open_managed(root.path(), owner.clone()).expect("store");
    let session = "io-budget";
    store
        .prepare_session(session, SessionPreparationMode::New)
        .expect("prepare");
    let journal = root.path().join(session).join("events.cbor");
    let len = || std::fs::metadata(&journal).expect("journal").len() as usize;
    let now = tau_proto::UnixMicros::new(7);

    // Fail three successive payloads after the header and a large prefix.
    *backend.traffic() = Traffic::default();
    backend.inject_short_writes(vec![(2, PREFIX), (4, PREFIX), (6, PREFIX)]);
    let start = std::time::Instant::now();
    store
        .append_session_event_at(session, None, message("x".repeat(PREFIX)), now)
        .expect("seed");
    assert_eq!(
        owner.wait_for_latest_durability_for_test(Duration::from_secs(2)),
        DurabilityBarrierOutcome::Durable
    );
    // The actual FIFO must honor all three backoff intervals.
    assert!(start.elapsed() >= Duration::from_millis(25 + 50 + 100));
    let seed = len();
    assert!((PREFIX..=PREFIX + 1024).contains(&seed));
    let retry = std::mem::take(&mut *backend.traffic());
    assert_eq!(retry.truncates, 3, "{retry:?}");
    assert_eq!(retry.written, seed + 3 * (8 + PREFIX), "{retry:?}");

    let mut expected = 0;
    for seq in 1..=N {
        let record = crate::PersistedSessionEvent {
            seq: crate::PersistedSessionEventSeq::new(seq as u64),
            source: None,
            event: message("tick".to_owned()),
            recorded_at: now,
        };
        let mut encoded = Vec::new();
        ciborium::into_writer(&record, &mut encoded).expect("encode");
        expected += 8 + encoded.len();
        store
            .append_session_event_at(session, None, record.event, now)
            .expect("append");
    }
    owner
        .release(
            &store.managed_persistence_leases(session),
            Duration::from_secs(2),
        )
        .expect("drain");
    let io = std::mem::take(&mut *backend.traffic());
    eprintln!("seed={seed} retry={retry:?} append={io:?}");
    assert!(expected <= N * 1024);
    assert_eq!(len() - seed, expected);
    assert_eq!(io.written, expected, "{io:?}");
    assert!(io.writes <= 2 * N, "{io:?}");
    assert_eq!(io.truncates, 0);
    assert_eq!((io.reads, io.read_bytes), (0, 0));
    assert!((1..=N).contains(&io.data_syncs), "{io:?}");
    assert_eq!(io.full_syncs, 0);
    store.finish_managed_release(session);
    drop(store);
    drop(owner);
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("restart"));
    let mut reopened = SessionStore::open_managed(root.path(), owner).expect("reopen");
    reopened
        .prepare_session(session, SessionPreparationMode::Resume)
        .expect("resume");
    let events = reopened.session_events(session).expect("events");
    assert_eq!(events.len(), N + 1);
    assert_eq!(events[0].event, message("x".repeat(PREFIX)));
}
