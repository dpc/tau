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
    assert_eq!(b.runtime.lock_manager.release_agent(&owner), 0);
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
            let mut cfg = b.runtime.config.clone();
            cfg.dir_lock.backend = DirLockBackendConfig::Filesystem;
            cfg.dir_lock.state_dir = Some(b.dir.path().join("locks"));
            b.runtime
                .apply_config("core-shell".parse().expect("instance"), None, cfg)
                .expect("configure filesystem locking");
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
    assert_eq!(b.runtime.lock_manager.release_agent(&b.owner), 0);
}
