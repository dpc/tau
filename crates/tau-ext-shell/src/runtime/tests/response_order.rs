//! Drive direct starts through the live shell scheduler and actual lock
//! backends.
use std::time::Duration;

use tau_proto::{AgentId, ObservationId, ToolName};

use super::*;
use crate::config::DirLockBackendConfig;

struct Batch {
    runtime: ShellRuntime,
    rx: mpsc::Receiver<HarnessInputMessage>,
    dir: tempfile::TempDir,
    owner: AgentId,
    declaration: ObservationId,
    phase: u32,
}

impl Batch {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("fixture"), "old").expect("fixture");
        let (tx, rx) = mpsc::channel();
        let mut runtime = ShellRuntime::new_for_test_harness(
            Output::channel(tx),
            ExtConfig::default(),
            DiscoverySourcePolicy::Environment,
            dir.path().canonicalize().expect("cwd"),
        );
        configure_runtime_dir_lock(&mut runtime, true);
        Self {
            runtime,
            rx,
            dir,
            owner: AgentId::parse("owner").expect("agent"),
            declaration: ObservationId::random(),
            phase: 0,
        }
    }

    fn use_filesystem(&mut self) {
        let mut cfg = self.runtime.config.clone();
        cfg.dir_lock.backend = DirLockBackendConfig::Filesystem;
        cfg.dir_lock.state_dir = Some(self.dir.path().join("locks"));
        self.runtime
            .apply_config("core-shell".parse().expect("instance"), None, cfg)
            .expect("configure filesystem locking");
    }

    fn start(&mut self, id: &str, name: &str, args: serde_json::Value) {
        let local = ToolName::new(name);
        self.runtime
            .handle_scoped_tool_started(
                tau_proto::ToolStarted {
                    agent_id: self.owner.clone(),
                    call_id: id.into(),
                    tool_name: ToolName::new(format!("remote_{name}")),
                    arguments: tau_proto::json_to_cbor(&args),
                    originator: tau_proto::PromptOriginator::User,
                    parent_call_id: None,
                    model_visible_name: None,
                    invocation_policy: tau_proto::ToolInvocationPolicy {
                        response_phase: Some(Box::new(tau_proto::ToolResponsePhase {
                            declaration: self.declaration,
                            preceding_barriers: self.phase,
                        })),
                        ..Default::default()
                    },
                },
                &local,
            )
            .expect("start");
    }

    fn lock(&mut self, id: &str, command: &str) {
        self.start(
            id,
            "dir_lock",
            serde_json::json!({"command":command,"directory":"."}),
        );
        self.phase += 1;
    }

    fn edit(&mut self) {
        self.start(
            "edit",
            "replace",
            serde_json::json!({"path":"fixture","edits":[{"oldText":"old","newText":"new"}]}),
        );
    }

    fn expect(&mut self, id: &str, outcome: &str) {
        let until = Instant::now() + Duration::from_secs(4);
        loop {
            self.runtime.drain_ordered_starts().expect("dispatch");
            assert!(Instant::now() < until, "timed out awaiting {id}");
            let Ok(HarnessInputMessage::Emit(emit)) =
                self.rx.recv_timeout(Duration::from_millis(2))
            else {
                continue;
            };
            let actual = match emit.event.as_ref() {
                Event::ToolProgressReported(e) if e.call_id.as_str() == "patch" => {
                    panic!("unexpected patch progress: {e:?}")
                }
                Event::AgentMetadataSetRequest(_) if id == "manual" && outcome == "cancel" => {
                    panic!("unexpected receipt")
                }
                Event::ToolResultReported(e) => (e.call_id.as_str(), "ok"),
                Event::ToolErrorReported(e) => (e.call_id.as_str(), "error"),
                Event::ToolCancelledReported(e) => (e.call_id.as_str(), "cancel"),
                _ => continue,
            };
            assert_eq!(actual, (id, outcome), "{:?}", emit.event);
            return;
        }
    }
}

#[test]
fn response_barriers_allow_overlap_but_join_before_unlock_and_reacquisition() {
    let mut b = Batch::new();
    let (hit, paused) = mpsc::sync_channel(1);
    let (resume, go) = mpsc::channel();
    b.runtime
        .cancellation
        .lifecycles
        .pause_before_lock_waiter_registration(hit, go);
    b.lock("first", "update");
    paused
        .recv_timeout(Duration::from_secs(2))
        .expect("before lock");
    let (hit, paused) = mpsc::sync_channel(1);
    let (finish, go) = mpsc::channel();
    b.runtime.cancellation.lifecycles.pause_after_lock(hit, go);
    b.edit();
    b.start("missing", "read", serde_json::json!({"path":"absent"}));
    b.lock("cleanup", "unlock");
    b.start("between", "workdir", serde_json::json!({}));
    b.lock("second", "update");
    b.lock("release", "unlock");
    let owner = b.owner.clone();
    b.owner = AgentId::parse("other").expect("other");
    b.phase = 0;
    b.start("independent", "workdir", serde_json::json!({}));
    b.expect("independent", "ok");
    resume.send(()).expect("resume");
    b.expect("first", "ok");
    b.expect("missing", "error");
    paused
        .recv_timeout(Duration::from_secs(2))
        .expect("automatic lock");
    assert_eq!(
        std::fs::read_to_string(b.dir.path().join("fixture")).expect("read fixture"),
        "old"
    );
    finish.send(()).expect("finish");
    for id in ["edit", "cleanup", "between", "second", "release"] {
        b.expect(id, "ok");
    }
    assert_eq!(
        std::fs::read_to_string(b.dir.path().join("fixture")).expect("read fixture"),
        "new"
    );
    assert!(b.runtime.lock_manager.release_agent(&owner).is_empty());
}

#[test]
fn response_barriers_fail_closed_and_allow_later_recovery() {
    let mut b = Batch::new();
    b.lock("first", "update");
    b.lock("duplicate", "update");
    b.edit();
    b.lock("skipped", "unlock");
    b.expect("first", "ok");
    for id in ["duplicate", "edit", "skipped"] {
        b.expect(id, "error");
    }
    b.declaration = ObservationId::random();
    b.phase = 1; // Missing upstream rejection.
    b.lock("gap", "unlock");
    b.expect("gap", "error");
    b.declaration = ObservationId::random();
    b.phase = 0;
    b.lock("recovery", "unlock");
    b.expect("recovery", "ok");
    assert_eq!(
        std::fs::read_to_string(b.dir.path().join("fixture")).expect("read fixture"),
        "old"
    );
}

#[test]
fn response_barriers_cancel_only_the_parked_suffix() {
    let mut b = Batch::new();
    b.lock("first", "update");
    b.lock("cleanup", "unlock");
    b.lock("cancel", "update");
    b.edit();
    b.runtime
        .handle_tool_cancel_request(tau_proto::ToolCancelRequest {
            target_call_id: "cancel".into(),
        });
    // The first worker may have completed before cancellation.
    let mut terminals = Vec::new();
    let until = Instant::now() + Duration::from_secs(4);
    while terminals.len() < 4 {
        assert!(Instant::now() < until);
        b.runtime.drain_ordered_starts().expect("drain");
        if let Ok(HarnessInputMessage::Emit(emit)) = b.rx.recv_timeout(Duration::from_millis(2)) {
            match *emit.event {
                Event::ToolResultReported(e) => terminals.push((e.call_id.to_string(), "ok")),
                Event::ToolErrorReported(e) => terminals.push((e.call_id.to_string(), "error")),
                Event::ToolCancelledReported(e) => {
                    assert_eq!(e.display.expect("parked barrier").args, "update .");
                    terminals.push((e.call_id.to_string(), "cancel"))
                }
                _ => {}
            }
        }
    }
    terminals.sort();
    assert_eq!(
        terminals,
        [
            ("cancel".into(), "cancel"),
            ("cleanup".into(), "ok"),
            ("edit".into(), "error"),
            ("first".into(), "ok")
        ]
    );
}

#[test]
fn response_barriers_never_consume_a_replacement_grant() {
    for filesystem in [false, true] {
        let mut b = Batch::new();
        if filesystem {
            b.use_filesystem();
        }
        let (hit, paused) = mpsc::sync_channel(1);
        let (resume, go) = mpsc::channel();
        b.runtime.cancellation.lifecycles.pause_after_lock(hit, go);
        b.lock("first", "update");
        b.edit();
        b.lock("stale", "unlock");
        b.expect("first", "ok");
        let until = Instant::now() + Duration::from_secs(4);
        while paused.recv_timeout(Duration::from_millis(2)).is_err() {
            assert!(Instant::now() < until);
            b.runtime.drain_ordered_starts().expect("drain");
        }
        let path = b.dir.path().canonicalize().expect("canonical path");
        b.runtime
            .lock_manager
            .force_unlock_overlapping(&path)
            .expect("force release");
        resume.send(()).expect("resume");
        b.expect("edit", "error");
        b.runtime
            .lock_manager
            .acquire_manual("replacement".into(), b.owner.clone(), path.clone(), || {})
            .expect("replace grant");
        b.expect("stale", "error");
        b.runtime
            .lock_manager
            .unlock_manual(&b.owner, &path)
            .expect("replacement retained");
        assert_eq!(
            std::fs::read_to_string(path.join("fixture")).expect("read fixture"),
            "old"
        );
    }
}

/// A dequeued barrier must not resurrect ownership after disable clears it.
#[test]
fn response_barriers_disable_before_waiter_registration() {
    let mut b = Batch::new();
    let (hit, paused) = mpsc::sync_channel(1);
    let (resume, go) = mpsc::channel();
    b.runtime
        .cancellation
        .lifecycles
        .pause_before_lock_waiter_registration(hit, go);
    b.lock("update", "update");
    paused
        .recv_timeout(Duration::from_secs(2))
        .expect("before registration");
    b.edit();
    configure_runtime_dir_lock(&mut b.runtime, false);
    resume.send(()).expect("resume");
    b.expect("update", "cancel");
    b.expect("edit", "error");
    assert!(b.runtime.lock_manager.release_agent(&b.owner).is_empty());
}

impl Batch {
    fn pause_registration(&mut self) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (hit, paused) = mpsc::sync_channel(1);
        let (resume, go) = mpsc::channel();
        self.runtime
            .cancellation
            .lifecycles
            .pause_before_lock_waiter_registration(hit, go);
        (paused, resume)
    }

    fn retire(&mut self, reason: Retirement) {
        match reason {
            Retirement::Unload => {
                self.runtime
                    .handle_session_agent_unloaded(tau_proto::SessionAgentUnloaded {
                        session_id: tau_proto::SessionId::parse("session").expect("session"),
                        agent_id: self.owner.clone(),
                    })
            }
            Retirement::Delegate => {
                self.runtime
                    .start_agent_owners
                    .insert("delegate".into(), self.owner.clone());
                self.runtime
                    .handle_start_agent_result(tau_proto::StartAgentResult {
                        query_id: "delegate".into(),
                        text: "done".into(),
                        error: None,
                    });
            }
            Retirement::Shutdown => self.runtime.shutdown(),
        }
    }
}

#[derive(Clone, Copy)]
enum Retirement {
    Unload,
    Delegate,
    Shutdown,
}

/// Keep the conflicting manual lock through the barrier assertion but always
/// release it before joining workers, including on timeout.
struct Holder(DirLockManager, AgentId);
impl Drop for Holder {
    fn drop(&mut self) {
        self.0.release_agent(&self.1);
    }
}

#[test]
fn automatic_wait_cancel_releases_fifo_and_response_barrier() {
    for filesystem in [false, true] {
        for registered in [false, true] {
            let mut b = Batch::new();
            if filesystem {
                b.use_filesystem();
            }
            let root = b.dir.path().canonicalize().expect("root");
            for sub in ["x", "y", "z"] {
                std::fs::create_dir(root.join(sub)).expect("subdir");
            }
            let holder = Holder(
                b.runtime.lock_manager.clone(),
                AgentId::parse("holder").expect("holder"),
            );
            holder
                .0
                .acquire_manual("hold".into(), holder.1.clone(), root.join("x"), || {})
                .expect("block x");

            let (paused, resume) = if registered {
                let (hit, paused) = mpsc::sync_channel(1);
                let (resume, go) = mpsc::channel();
                b.runtime
                    .cancellation
                    .lifecycles
                    .pause_before_wait_progress(hit, go);
                (paused, resume)
            } else {
                b.pause_registration()
            };
            b.start("patch", "apply_patch", serde_json::json!("*** Begin Patch\n*** Add File: x/new\n+x\n*** Add File: y/new\n+y\n*** End Patch"));
            b.start(
                "barrier",
                "dir_lock",
                serde_json::json!({"command":"update","directory":"z"}),
            );
            paused
                .recv_timeout(Duration::from_secs(4))
                .expect("automatic handoff");
            b.runtime
                .handle_tool_cancel_request(tau_proto::ToolCancelRequest {
                    target_call_id: "patch".into(),
                });
            b.expect("patch", "cancel");
            resume.send(()).expect("resume patch");
            b.expect("barrier", "ok");
            assert!(!b.runtime.lock_manager.cancel_waiting_call(&"patch".into()));
            assert!(!root.join("x/new").exists() && !root.join("y/new").exists());
            b.owner = AgentId::parse("other").expect("other");
            b.start(
                "independent",
                "dir_lock",
                serde_json::json!({"command":"update","directory":"y"}),
            );
            b.expect("independent", "ok");
        }
    }
}

#[test]
fn automatic_wait_worker_exits_before_retirement_sweeps_locks() {
    for_each_retirement(|mut b, reason, filesystem| {
        // An independent grant makes a prematurely executed sweep observable.
        let sentinel = tempfile::tempdir().expect("sentinel");
        let path = sentinel.path().canonicalize().expect("sentinel path");
        let locks = b.runtime.lock_manager.clone();
        let owner = b.owner.clone();
        locks
            .acquire_manual("sentinel".into(), owner.clone(), path.clone(), || {})
            .expect("sentinel grant");
        let other = if filesystem {
            let foreign = DirLockManager::default();
            foreign
                .configure(&b.runtime.config.dir_lock)
                .expect("second filesystem instance");
            foreign
        } else {
            locks.clone()
        };
        let blocker = other
            .acquire_auto(
                "hold".into(),
                AgentId::parse("other").expect("other"),
                vec![b.dir.path().canonicalize().expect("root")],
                || {},
            )
            .expect("hold");
        let (paused, resume) = b.pause_registration();
        b.edit();
        paused
            .recv_timeout(Duration::from_secs(4))
            .expect("before registration");
        b.lock("parked", "update");
        b.start("suffix", "read", serde_json::json!({"path":"fixture"}));
        b.runtime
            .cancellation
            .lifecycles
            .before_lock_sweep(&"edit".into(), move |done| {
                resume.send(()).expect("resume");
                let until = Instant::now() + Duration::from_secs(4);
                while !done() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(2));
                }
                let settled = done();
                drop(blocker);
                assert!(settled, "worker stranded before sweep");
                locks
                    .unlock_manual(&owner, &path)
                    .expect("sweep ran before retirement");
            });
        b.retire(reason);
        for id in ["parked", "suffix", "edit"] {
            b.runtime
                .handle_tool_cancel_request(tau_proto::ToolCancelRequest {
                    target_call_id: id.into(),
                });
        }
        b.runtime.final_shutdown();
        let mut cancelled = Vec::new();
        for message in b.rx.try_iter() {
            if let HarnessInputMessage::Emit(emit) = message {
                match *emit.event {
                    Event::ToolCancelledReported(c) => {
                        cancelled.push(c.call_id.as_str().to_owned())
                    }
                    Event::ToolErrorReported(_) | Event::ToolResultReported(_) => {
                        panic!("unexpected terminal: {:?}", emit.event)
                    }
                    _ => {}
                }
            }
        }
        if matches!(reason, Retirement::Delegate) {
            cancelled.sort();
            assert_eq!(cancelled, ["edit", "parked", "suffix"]);
        } else {
            assert!(cancelled.is_empty());
        }
        assert_eq!(
            std::fs::read_to_string(b.dir.path().join("fixture")).expect("read"),
            "old"
        );
    });
}

#[test]
fn unphased_manual_admission_cannot_restore_retired_ownership() {
    for_each_retirement(|mut b, reason, _| {
        let (paused, resume) = b.pause_registration();
        b.manual();
        paused
            .recv_timeout(Duration::from_secs(4))
            .expect("before registration");
        b.retire(reason);
        resume.send(()).expect("resume");
        b.expect("manual", "cancel");
        assert!(b.runtime.lock_manager.release_agent(&b.owner).is_empty());
    });
}

impl Batch {
    fn manual(&mut self) {
        // Exercise the production grant receipt path for unphased updates.
        self.runtime.bound_session_id = Some("session".parse().expect("session"));
        schedule_runtime_tool(
            &mut self.runtime,
            "manual".into(),
            "dir_lock",
            tau_proto::json_to_cbor(&serde_json::json!({"command":"update","directory":"."})),
            self.owner.clone(),
        );
    }
}

#[test]
fn queued_manual_cannot_grant_between_retirement_and_sweep() {
    for_each_retirement(|mut b, reason, _| {
        let locks = b.runtime.lock_manager.clone();
        let owner = b.owner.clone();
        let blocker = locks
            .acquire_auto(
                "hold".into(),
                AgentId::parse("other").expect("other"),
                vec![b.dir.path().canonicalize().expect("root")],
                || {},
            )
            .expect("block");
        b.manual();
        wait_for_tool_progress(&b.rx, &"manual".into());
        b.runtime
            .cancellation
            .lifecycles
            .before_lock_sweep(&"manual".into(), move |done| {
                drop(blocker);
                let until = Instant::now() + Duration::from_secs(4);
                while !done() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(2));
                }
                assert!(done(), "worker stranded before sweep");
                assert!(locks.release_agent(&owner).is_empty());
            });
        b.retire(reason);
        b.expect("manual", "cancel");
    });
}

#[test]
fn unphased_manual_rechecks_cancel_and_disable_before_registration() {
    for filesystem in [false, true] {
        for disable in [false, true] {
            let mut b = Batch::new();
            if filesystem {
                b.use_filesystem();
            }
            let (paused, resume) = b.pause_registration();
            b.manual();
            paused
                .recv_timeout(Duration::from_secs(4))
                .expect("before registration");
            if disable {
                for enable in [false, true] {
                    let mut cfg = b.runtime.config.clone();
                    cfg.dir_lock.enable = enable;
                    b.runtime
                        .apply_config("core-shell".parse().expect("instance"), None, cfg)
                        .expect("toggle");
                }
            } else {
                b.runtime
                    .handle_tool_cancel_request(tau_proto::ToolCancelRequest {
                        target_call_id: "manual".into(),
                    });
            }
            resume.send(()).expect("resume");
            b.expect("manual", "cancel");
            b.lock("fresh", "update");
            b.expect("fresh", "ok");
        }
    }
}

fn for_each_retirement(mut check: impl FnMut(Batch, Retirement, bool)) {
    for filesystem in [false, true] {
        for reason in [
            Retirement::Unload,
            Retirement::Delegate,
            Retirement::Shutdown,
        ] {
            let mut b = Batch::new();
            if filesystem {
                b.use_filesystem();
            }
            check(b, reason, filesystem);
        }
    }
}
