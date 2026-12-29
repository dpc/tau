//! Bounded schedules at public API cuts, not races inside a fold or worker.
//! Barriers force progress for deterministic observations; they are not
//! prerequisites for real eviction (nor guarantees about a crash).

#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

fn schedules<T: Copy>(left: &[T], right: &[T]) -> Vec<Vec<T>> {
    if left.is_empty() || right.is_empty() {
        return vec![[left, right].concat()];
    }
    let mut traces = Vec::new();
    for (a, b) in [(left, right), (right, left)] {
        for mut trace in schedules(&a[1..], b) {
            trace.insert(0, a[0]);
            traces.push(trace);
        }
    }
    traces
}

fn with_stream(run: impl FnOnce(&SemanticPersistenceOwner, &mut AgentStore, &AgentId)) {
    // Prefer memory-backed journals to avoid hundreds of disk flushes.
    #[cfg(target_os = "linux")]
    let temp = tempfile::Builder::new()
        .permissions(PermissionsExt::from_mode(0o700))
        .tempdir_in("/dev/shm")
        .or_else(|_| tempfile::tempdir())
        .expect("root");
    #[cfg(not(target_os = "linux"))]
    let temp = tempfile::tempdir().expect("root");
    let owner = Arc::new(SemanticPersistenceOwner::new(Default::default()).expect("owner"));
    let mut store = AgentStore::open_managed(temp.path(), owner.clone()).expect("store");
    let agent = AgentId::parse("frontier").expect("id");
    store.reserve_new_agent(agent.as_str()).expect("reserve");
    run(&owner, &mut store, &agent);
}

fn flush(owner: &SemanticPersistenceOwner) {
    owner.pause_frame_writes_for_test(false);
    assert_eq!(
        owner.wait_for_latest_durability_for_test(Duration::from_secs(2)),
        crate::DurabilityBarrierOutcome::Durable
    );
}

#[derive(Clone, Copy, Debug)]
enum Cache {
    Accept,
    Flush,
    Capture,
    Install,
}

/// Interleave one read with both partitions of two accepted records into
/// nonempty write batches. Sweep at every cut or only after release.
#[test]
fn bounded_history_cache_handoff() {
    use Cache::*;
    let mut count = 0;
    for batches in [
        &[Accept, Accept, Flush][..],
        &[Accept, Flush, Accept, Flush],
    ] {
        for trace in schedules(batches, &[Capture, Install]) {
            for sweep in [false, true] {
                with_stream(|owner, store, agent| check_cache(owner, store, agent, &trace, sweep));
                count += 1;
            }
        }
    }
    assert_eq!(count, 50);
}

fn check_cache(
    owner: &SemanticPersistenceOwner,
    store: &mut AgentStore,
    agent: &AgentId,
    trace: &[Cache],
    sweep: bool,
) {
    let mut accepted = vec![started_event(agent)];
    store
        .append_agent_event(agent.as_str(), None, accepted[0].clone())
        .expect("create");
    flush(owner);
    let mut written = 1;
    let mut first = 0;
    let mut read = None;
    for (index, action) in trace.iter().enumerate() {
        let cut = format!("{trace:?} sweep={sweep} step={index}");
        match action {
            Cache::Accept => {
                owner.pause_frame_writes_for_test(true);
                let event = display_name_event(agent, &format!("name-{}", accepted.len()));
                store
                    .append_agent_event(agent.as_str(), None, event.clone())
                    .expect(&cut);
                accepted.push(event);
            }
            Cache::Flush => {
                flush(owner);
                written = accepted.len();
            }
            Cache::Capture => {
                let prefix = store.agent_history_prefix(agent).expect(&cut).expect(&cut);
                assert_eq!(prefix.next_seq().get(), written as u64, "{cut}");
                read = Some((written, prefix.prefetch().expect(&cut)));
            }
            Cache::Install => {
                store
                    .install_agent_history_prefix(read.take().expect("captured").1)
                    .expect(&cut);
                first = 0;
            }
        }
        let pin = read.as_ref().map(|(end, _)| *end);
        for evict in [false, true] {
            if evict {
                if !sweep && index + 1 != trace.len() {
                    break;
                }
                store
                    .evict_agent_history(agent, pin.map(|n| n as u64))
                    .expect(&cut);
                first = pin.unwrap_or(written);
            }
            let history = &store.managed_projections[agent].history;
            assert_eq!(
                history.first_resident_seq, first as u64,
                "{cut} evict={evict}"
            );
            assert_eq!(history.records.len(), accepted.len() - first, "{cut}");
            for (seq, record) in (first..).zip(history.records.iter()) {
                assert_eq!(record.seq.get(), seq as u64, "{cut}");
                assert_eq!(record.event, accepted[seq], "{cut}");
            }
            assert_eq!(
                store.resident_agent_records(agent).is_some(),
                first == 0,
                "{cut}"
            );
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Wake {
    Progress,
    Drain,
    Enable,
    Register,
}

/// One callback, one enable, two writes and one intervening drain in
/// every order. No other operational edges (pressure or failure).
#[test]
fn bounded_history_wake_edges() {
    use Wake::*;
    let mut count = 0;
    for order in [[Enable, Register], [Register, Enable]] {
        for base in schedules(&[Progress, Progress], &[Drain]) {
            for trace in schedules(&order, &base) {
                with_stream(|owner, store, agent| check_wakes(owner, store, agent, &trace));
                count += 1;
            }
        }
    }
    assert_eq!(count, 60);
}

fn check_wakes(
    owner: &SemanticPersistenceOwner,
    store: &mut AgentStore,
    agent: &AgentId,
    trace: &[Wake],
) {
    use Wake::*;
    let calls = Arc::new(AtomicUsize::new(0));
    let mut writes = [started_event(agent), display_name_event(agent, "next")].into_iter();
    let mut pending = false;
    let mut enabled = false;
    let mut registered = false;
    let mut delivered = 0;
    for (index, action) in trace.iter().enumerate() {
        let before = calls.load(Ordering::SeqCst);
        match action {
            Progress => {
                store
                    .append_agent_event(agent.as_str(), None, writes.next().expect("next event"))
                    .expect("append");
                flush(owner);
                pending = true;
            }
            Drain => {
                assert_eq!(
                    owner.drain_operational_status().agent_history_readable,
                    pending,
                    "{trace:?}"
                );
                pending = false;
                delivered = before;
            }
            Enable => {
                owner.enable_agent_history_wakes();
                enabled = true;
            }
            Register => {
                let calls = calls.clone();
                owner.set_operational_wake(Arc::new(move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                }));
                registered = true;
            }
        }
        assert_eq!(
            calls.load(Ordering::SeqCst) > delivered,
            registered && enabled && pending,
            "{trace:?} step={index}"
        );
    }
    assert_eq!(
        owner.drain_operational_status().agent_history_readable,
        pending,
        "{trace:?}"
    );
    assert!(
        !owner.drain_operational_status().agent_history_readable,
        "{trace:?}"
    );
}
