//! Exhaust the gap between selecting a shared frame and acknowledging it.
//! Two logical peers, two appends, one outstanding write across both peers.
//! A can pause once and either close or be replaced once; B stays connected.
//! No socket traffic or scans that would have to sleep at the live tail.

use tau_core::{SharedConsumerId, SharedDeliveryTarget};

use super::*;

#[derive(Clone, Copy, Debug)]
enum Step {
    Append(u8),
    Pause,
    Resume,
    Close,
    Replace,
    Select(usize),
    Ack,
}

/// Keep immutable recipients by generation, not mutable pending sets. A
/// generation owes every addressed position at or beyond its next cursor.
struct History {
    recipients: Vec<Vec<SharedConsumerId>>,
    peers: [Option<SharedConsumerId>; 2],
    cursors: [usize; 2],
    paused: bool,
    close: Option<usize>,
}

impl History {
    fn target(&self, peer: usize) -> Option<usize> {
        let id = self.peers[peer]?;
        let end = if peer == 0 { self.close } else { None };
        (self.cursors[peer]..end.unwrap_or(self.recipients.len()))
            .find(|&seq| self.recipients[seq].contains(&id))
    }

    fn check(&self, log: &EventLog, trace: &[Step]) {
        let inner = log.inner.lock().expect("log");
        let tail = self.recipients.len();
        assert_eq!(inner.next_egress_seq.0 as usize, tail, "{trace:?}");
        assert_eq!(
            inner.consumers.len(),
            self.peers.iter().flatten().count(),
            "{trace:?}"
        );
        let mut first = tail;
        for (i, peer) in self.peers.iter().enumerate() {
            if let Some(id) = peer {
                let state = inner.consumers[id];
                assert_eq!(state.cursor.0 as usize, self.cursors[i], "{trace:?}");
                assert_eq!(state.catch_up_paused, i == 0 && self.paused, "{trace:?}");
                assert_eq!(
                    state.close_after.map(|seq| seq.0 as usize),
                    if i == 0 { self.close } else { None },
                    "{trace:?}"
                );
                first = first.min(self.cursors[i]);
            }
        }
        assert_eq!(inner.retained.len(), tail - first, "{trace:?}");
        for (seq, entry) in (first..tail).zip(&inner.retained) {
            let owed: HashSet<_> = self
                .peers
                .iter()
                .enumerate()
                .filter(|(i, _)| self.cursors[*i] <= seq)
                .filter_map(|(_, peer)| *peer)
                .filter(|id| self.recipients[seq].contains(id))
                .collect();
            assert_eq!(entry.seq.0 as usize, seq, "{trace:?}");
            assert_eq!(entry.pending_targets, owed, "{trace:?} at {seq}");
            assert_eq!(
                entry.payload.is_some(),
                !owed.is_empty(),
                "{trace:?} at {seq}"
            );
        }
    }
}

fn replay(trace: &[Step]) -> Vec<Step> {
    use Step::*;
    let log = EventLog::new();
    let mut history = History {
        recipients: Vec::new(),
        peers: [Some(log.register_consumer()), Some(log.register_consumer())],
        cursors: [0, 0],
        paused: false,
        close: None,
    };
    let mut flight = None;
    for &step in trace {
        let tail = history.recipients.len();
        match step {
            Append(mask) => {
                let ids: Vec<_> = history
                    .peers
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| mask & (1 << i) != 0)
                    .filter_map(|(_, id)| *id)
                    .collect();
                let targets: Vec<_> = ids
                    .iter()
                    .map(|&id| SharedDeliveryTarget::new(log.group(), id))
                    .collect();
                let admitted = log.append_egress(routed_notice(&tail.to_string()), &targets);
                assert_eq!(admitted, targets, "{trace:?}");
                history.recipients.push(ids);
            }
            Pause | Resume => {
                history.paused = matches!(step, Pause);
                log.set_catch_up_paused(
                    history.peers[0].expect("enabled operation"),
                    history.paused,
                );
            }
            Close => {
                log.close_consumer_after_current(history.peers[0].expect("enabled operation"));
                history.close = Some(tail);
                history.paused = false;
            }
            Replace => {
                let old = history.peers[0].expect("enabled operation");
                log.retire_consumer(old);
                let new = log.register_consumer();
                assert_ne!(old, new, "{trace:?}");
                history.peers[0] = Some(new);
                history.cursors[0] = tail;
                history.paused = false;
            }
            Select(i) => {
                let id = history.peers[i].expect("enabled operation");
                let selected = log.next_egress(id);
                if let Some(seq) = history.target(i) {
                    let pending = selected.unwrap_or_else(|| panic!("{trace:?} missing {seq}"));
                    assert_eq!(pending.seq.0 as usize, seq, "{trace:?}");
                    assert_eq!(
                        pending.frame(),
                        &routed_notice(&seq.to_string()).frame,
                        "{trace:?}"
                    );
                    history.cursors[i] = seq;
                    flight = Some((i, id, pending));
                } else {
                    assert!(selected.is_none(), "{trace:?}");
                    history.peers[i] = None;
                }
            }
            Ack => {
                let (i, id, pending) = flight.take().expect("enabled operation");
                log.acknowledge_egress(id, &pending);
                if history.peers[i] == Some(id) {
                    history.cursors[i] += 1;
                }
            }
        }
    }
    history.check(&log, trace);

    let mut choices = Vec::new();
    if history.recipients.len() < 2 {
        choices.extend(
            (0..4)
                .filter(|mask| history.peers[0].is_some() || mask & 1 == 0)
                .map(Append),
        );
    }
    if history.close.is_none() {
        if history.paused {
            choices.push(Resume);
        } else if !trace.iter().any(|step| matches!(step, Pause)) {
            choices.push(Pause);
        }
        if !trace.iter().any(|step| matches!(step, Replace)) {
            choices.extend([Close, Replace]);
        }
    }
    if flight.is_some() {
        choices.push(Ack);
    } else {
        if !history.paused
            && history.peers[0].is_some()
            && (history.target(0).is_some() || history.close.is_some())
        {
            choices.push(Select(0));
        }
        if history.target(1).is_some() {
            choices.push(Select(1));
        }
    }
    choices
}

#[test]
fn bounded_split_acknowledgements() {
    use Step::*;
    let mut queue = VecDeque::from([Vec::new()]);
    let mut counts = [0; 7];
    let mut stale_ack = false;
    let mut paused_close = false;
    let mut sparse_release = false;
    while let Some(trace) = queue.pop_front() {
        let choices = replay(&trace);
        counts[trace.len()] += 1;
        stale_ack |= matches!(
            trace.as_slice(),
            [Append(3), Select(0), Replace, Append(1), Ack]
        );
        paused_close |= matches!(
            trace.as_slice(),
            [Pause, Append(2), Close, Append(1), Select(0)]
        );
        sparse_release |= matches!(trace.as_slice(), [Append(1), Append(2), Select(1), Ack]);
        if trace.len() < 6 {
            for next in choices {
                let mut child = trace.clone();
                child.push(next);
                queue.push_back(child);
            }
        }
    }
    assert_eq!(counts, [1, 7, 49, 276, 1039, 2813, 6057]);
    assert!(stale_ack && paused_close && sparse_release);
}
