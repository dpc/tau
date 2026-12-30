use std::cell::Cell;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::mpsc;
use std::time::Duration;

use super::*;
use crate::tool_lifecycle::ToolLifecycleRegistry;

#[test]
fn socket_target_accepts_local_resolver_aliases() {
    for name in ["test_backend", "test_backend.service_net."] {
        let target = target::Target::parse(format!("{name}:8080")).expect("resolver alias");
        assert!(matches!(target, target::Target::Host(host, 8080) if host == name));
    }

    for malformed in [
        "test_backend..net:8080",
        "-test_backend:8080",
        "test_backend-:8080",
        "test_backend/net:8080",
        "test_backend:0",
        "test_backend:65536",
        "999.0.0.1:8080",
        "::1:8080",
    ] {
        assert!(
            target::Target::parse(malformed.to_owned()).is_err(),
            "{malformed}"
        );
    }
}

#[test]
fn retired_control_releases_capacity_before_reload() {
    enum Retirement {
        Monitor,
        Close,
        Unload,
    }
    for retirement in [Retirement::Monitor, Retirement::Close, Retirement::Unload] {
        let id = tau_proto::AgentId::parse("owner").expect("agent");
        let mut registry = Registry::default();
        registry.loaded(id.clone());
        let caller = registry.caller(&id);
        let lifecycle = ToolLifecycleRegistry::default().admit(
            tau_proto::ToolCallId::new("control"),
            tau_proto::ToolName::new("socket_expose"),
            id.clone(),
            Output::channel(mpsc::channel().0),
        );
        let _pending: Vec<_> = (0..7)
            .map(|_| Slot::acquire(&caller.slots).expect("pending"))
            .collect();
        let (release, held) = mpsc::channel::<()>();
        let (report, observed) = mpsc::channel();
        let weak = caller.owner.clone();
        let setup = setup::Setup {
            control: setup::Control::OnDrop(Box::new(move || {
                // Pause at revocation: could a concurrent unload take an
                // empty map and finish while the eighth slot is still held?
                let owner = weak.upgrade().expect("generation");
                let can_retire = owner.try_lock().is_ok_and(|map| map.is_some());
                report.send(can_retire).expect("report");
            })),
            field: ("socket".into(), "fixture".into()),
            worker: Box::new(move || {
                let _ = held.recv();
            }),
        };
        let owner = caller.owner.upgrade().expect("loaded");
        let result = caller
            .install(
                &owner,
                setup,
                Slot::acquire(&caller.slots).expect("last slot"),
                &lifecycle,
            )
            .expect("install");
        assert!(Slot::acquire(&caller.slots).is_none());
        match retirement {
            Retirement::Monitor => release.send(()).expect("finish monitor"),
            Retirement::Close => {
                let handle = tau_proto::cbor_text_field(&result, "handle").expect("handle");
                Caller::close(&owner, &handle, &lifecycle).expect("close");
            }
            Retirement::Unload => registry.retire(&id),
        }
        let can_retire = observed
            .recv_timeout(Duration::from_secs(5))
            .expect("revocation");
        assert!(!can_retire, "unload can bypass cleanup");
        if !matches!(retirement, Retirement::Close) {
            registry.loaded(id.clone());
        }
        let _replacement = Slot::acquire(&registry.caller(&id).slots).expect("immediate reuse");
        drop(release);
    }
}

#[test]
fn stopped_forward_skips_ready_backlog() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("socket");
    let listener = UnixListener::bind(&path).expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let _client = UnixStream::connect(path).expect("backlog");
    let (stop, stopped) = UnixStream::pair().expect("stop");
    drop(stop);
    let count = Cell::new(0);
    relay::accept_loop(
        listener,
        stopped,
        || count.get() > 0,
        |_| count.set(count.get() + 1),
    );
    assert_eq!(count.get(), 0);
}
