//! SPEC-tau-ext-shell-directory-locking: three arrivals without sleeps.
//! The wait callback parks an earlier request while we drive the rest, then
//! cancels it even if it became eligible. No abandonment or progress claim.

use Kind::*;
use Outcome::*;

use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Update,
    Mutation,
    Shell,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    Grant,
    Queue,
    Duplicate,
    ReadOnly,
    Conflict,
    Released,
}

#[derive(Clone, Copy, Debug)]
enum Release {
    Keep,
    Unlock,
    Force,
    DropGuard,
}

#[derive(Clone, Copy, Debug)]
struct Request {
    /// One of two independent agents.
    owner: &'static str,
    /// Bits for the two leaves; 3 denotes their parent.
    mask: u8,
    /// Manual, automatic, or conditional automatic.
    kind: Kind,
}

impl Request {
    fn dir(self) -> PathBuf {
        path(match self.mask {
            1 => "/tree/a",
            2 => "/tree/b",
            3 => "/tree",
            _ => unreachable!(),
        })
    }

    fn predict(self, history: &[(Request, Outcome)]) -> Outcome {
        let mut covered = false;
        let mut blocked = false;
        for &(prior, result) in history {
            if prior.mask & self.mask == 0 {
                continue;
            }
            match result {
                Grant if prior.owner == self.owner && prior.kind == Update => {
                    if self.kind == Update {
                        return Duplicate;
                    }
                    covered = prior.mask & self.mask == self.mask;
                    if !covered && self.kind == Mutation {
                        return Conflict;
                    }
                }
                Grant | Queue => blocked = true,
                _ => {}
            }
        }
        // A covering manual grant permits bypassing the queue and other
        // covered reentries, but not a guard orphaned by force release.
        if self.kind == Shell && !covered {
            return ReadOnly;
        }
        if blocked && !covered { Queue } else { Grant }
    }
}

#[derive(Debug)]
struct Trace {
    /// All requests in arrival order.
    requests: [Request; 3],
    /// Action on the first grant after arrival two.
    release: Release,
}

impl Trace {
    fn replay(&self, manager: &DirLockManager) {
        let mut guards = [None, None, None];
        self.arrive(manager, vec![], &mut guards);
        drop(guards);
        manager
            .force_unlock_overlapping(Path::new("/tree"))
            .expect("grant schedule");
        manager
            .acquire_manual("probe".into(), agent_id("probe"), path("/tree"), || {
                panic!("leak: {self:?}")
            })
            .expect("grant schedule");
    }

    fn arrive(
        &self,
        manager: &DirLockManager,
        mut history: Vec<(Request, Outcome)>,
        guards: &mut [Option<AutoDirLockGuard>; 3],
    ) {
        let index = history.len();
        if index == 3 {
            return;
        }
        if index == 2 && history[0].1 == Grant {
            let first = history[0].0;
            let dir = first.dir();
            match self.release {
                Release::Keep => {}
                Release::DropGuard => drop(guards[0].take().expect("grant schedule")),
                Release::Unlock => manager
                    .unlock_manual(&agent_id(first.owner), &dir)
                    .expect("grant schedule"),
                Release::Force => assert_eq!(
                    manager
                        .force_unlock_overlapping(&dir)
                        .expect("grant schedule")
                        .len(),
                    1,
                    "{self:?}"
                ),
            }
            if !matches!(self.release, Release::Keep) {
                history[0].1 = Released;
            }
        }
        let req = self.requests[index];
        let expected = req.predict(&history);
        history.push((req, expected));
        let id = ToolCallId::new(format!("call-{index}"));
        let owner = agent_id(req.owner);
        let parked = || {
            assert_eq!(expected, Queue, "{self:?} at {index}");
            self.arrive(manager, history.clone(), guards);
            // Only arrival one could have blocked arrival two. Arrival
            // three either queued behind it, ran disjointly, or reentered
            // the still-held manual grant. By now later waiters are gone.
            if index == 1 {
                let state = manager.inner.state.lock().expect("lock state");
                assert_eq!(
                    state.can_grant_waiter_at(0),
                    !matches!(self.release, Release::Keep),
                    "queued eligibility: {self:?}"
                );
            }
            assert!(manager.cancel_waiting_call(&id), "{self:?} at {index}");
        };
        let actual = if req.kind == Update {
            match manager.acquire_manual(id.clone(), owner, req.dir(), parked) {
                Ok(()) => Grant,
                Err(ManualLockAcquireError::AlreadyHeld { .. }) => Duplicate,
                Err(ManualLockAcquireError::Cancelled) => Queue,
                Err(e) => panic!("{self:?}: {e:?}"),
            }
        } else {
            let result = if req.kind == Shell {
                manager.acquire_auto_if_manual_covers(id.clone(), owner, vec![req.dir()], parked)
            } else {
                manager.acquire_auto(id.clone(), owner, vec![req.dir()], parked)
            };
            match result {
                Ok(g) => {
                    guards[index] = Some(g);
                    Grant
                }
                Err(LockAcquireError::Cancelled) => Queue,
                Err(LockAcquireError::NotCovered) => ReadOnly,
                Err(LockAcquireError::SelfConflict { .. }) => Conflict,
                Err(e) => panic!("{self:?}: {e:?}"),
            }
        };
        assert_eq!(actual, expected, "{self:?} at {index}");
        if actual != Queue {
            self.arrive(manager, history, guards);
        }
    }
}

#[test]
fn bounded_grant_histories() {
    let mut requests = vec![];
    for owner in ["alice", "bob"] {
        for mask in 1..=3 {
            for kind in [Update, Mutation, Shell] {
                requests.push(Request { owner, mask, kind });
            }
        }
    }
    let mut total = 0;
    let mut filesystem = 0;
    for &first in &requests {
        let releases: &[_] = match first.kind {
            Update => &[Release::Keep, Release::Unlock, Release::Force],
            Mutation => &[Release::Keep, Release::DropGuard],
            Shell => &[Release::Keep],
        };
        for &second in &requests {
            for &third in &requests {
                for &release in releases {
                    let trace = Trace {
                        requests: [first, second, third],
                        release,
                    };
                    trace.replay(&DirLockManager::default());
                    total += 1;
                    // Force out a covering grant with an active guard, then
                    // probe every request on the registry backend too.
                    if first.owner == "alice"
                        && first.mask == 3
                        && matches!(release, Release::Force)
                        && second.owner == "alice"
                        && second.mask == 1
                        && second.kind == Shell
                    {
                        let dir = tempfile::tempdir().expect("grant schedule");
                        trace.replay(&filesystem_lock_manager(dir.path()));
                        filesystem += 1;
                    }
                }
            }
        }
    }
    assert_eq!((total, filesystem), (11664, 18));
}
