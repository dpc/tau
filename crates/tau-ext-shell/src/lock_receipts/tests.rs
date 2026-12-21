use std::sync::mpsc;

use super::*;

fn drain(rx: &mpsc::Receiver<HarnessInputMessage>) -> Vec<Event> {
    rx.try_iter()
        .map(|frame| match frame {
            HarnessInputMessage::Emit(emit) => *emit.event,
            _ => panic!("expected event"),
        })
        .collect()
}

/// Exercise replay snapshots from live and reset owners, and check actual
/// outbound frames rather than the advisory's internal indices.
#[test]
fn replay_warns_only_for_an_outstanding_grant_from_a_reset_owner() {
    let (tx, rx) = mpsc::channel();
    let tx = Output::channel(tx);
    let mut state = LockReceipts::default();
    let ready = ExtensionContextReady {
        session_id: "grant-session".parse().expect("valid fixture ID"),
        agent_id: "owner".parse().expect("valid fixture ID"),
        agent_initialization_id: "init".parse().expect("valid fixture ID"),
    };
    let instance = "shell".parse().expect("valid fixture ID");
    let path = Path::new("/project");
    let writer = state.writer(&instance, &ready.session_id, &ready.agent_id);
    writer.acquired(&tx, path);
    let [Event::AgentMetadataSetRequest(first)]: [Event; 1] =
        drain(&rx).try_into().expect("exactly one emitted event")
    else {
        panic!("grant receipt");
    };
    state.restore(&instance, &first);
    state
        .ready(&tx, &instance, ready.clone())
        .expect("settle advisory protocol step");
    assert!(matches!(
        drain(&rx).as_slice(),
        [Event::ExtensionContextReady(_)]
    ));
    writer.released(&tx, path, writer.key(path).expect("current grant"));
    let [Event::AgentMetadataUnsetRequest(unset)]: [Event; 1] =
        drain(&rx).try_into().expect("exactly one emitted event")
    else {
        panic!("release");
    };
    assert_eq!(unset.key, first.key);
    state.unload(&ready.agent_id);
    state.restore(&instance, &first);
    state.unset(&unset);
    state
        .ready(&tx, &instance, ready.clone())
        .expect("settle advisory protocol step");
    assert!(matches!(
        drain(&rx).as_slice(),
        [Event::ExtensionContextReady(_)]
    ));
    let mut ids = Vec::new();
    for _ in 0..2 {
        state
            .writer(&instance, &ready.session_id, &ready.agent_id)
            .acquired(&tx, path);
        let [Event::AgentMetadataSetRequest(set)]: [Event; 1] =
            drain(&rx).try_into().expect("exactly one emitted event")
        else {
            panic!("reacquired");
        };
        state.unload(&ready.agent_id);
        state.restore(&instance, &set);
        state
            .ready(
                &tx,
                &instance,
                ExtensionContextReady {
                    agent_id: "other".parse().expect("valid fixture ID"),
                    ..ready.clone()
                },
            )
            .expect("settle advisory protocol step");
        assert!(matches!(
            drain(&rx).as_slice(),
            [Event::ExtensionContextReady(_)]
        ));
        state
            .ready(&tx, &instance, ready.clone())
            .expect("settle advisory protocol step");
        let [Event::ExtPassiveContextAppendRequest(req)]: [Event; 1] =
            drain(&rx).try_into().expect("exactly one emitted event")
        else {
            panic!("lost lock");
        };
        assert_eq!(req.agent_id, ready.agent_id);
        ids.push(req.operation_id.clone());
        state
            .ready(&tx, &instance, ready.clone())
            .expect("settle advisory protocol step");
        assert!(drain(&rx).is_empty());
        state
            .outcome(
                &tx,
                &tau_proto::ExtPassiveContextAppendResult {
                    session_id: ready.session_id.clone(),
                    agent_id: req.agent_id,
                    publisher: instance.clone(),
                    operation_id: req.operation_id,
                    outcome: tau_proto::PassiveContextAppendOutcome::Committed,
                },
            )
            .expect("settle advisory protocol step");
        assert!(
            matches!(drain(&rx).as_slice(),[Event::AgentMetadataUnsetRequest(u),Event::ExtensionContextReady(_)] if u.key==set.key)
        );
    }
    assert_ne!(ids[0], ids[1]);
}

/// A missing or intercepted acknowledgement has a finite per-owner cost;
/// a later load can retry only the append with identical identity and body.
#[test]
fn unconfirmed_lock_notice_releases_readiness_and_preserves_retry_identity() {
    let (out, rx) = mpsc::channel();
    let tx = Output::channel(out);
    let mut state = LockReceipts::default();
    let instance = "shell".parse().expect("valid fixture ID");
    let ready = ExtensionContextReady {
        agent_id: "owner".parse().expect("valid fixture ID"),
        session_id: "test".parse().expect("valid fixture ID"),
        agent_initialization_id: "load".parse().expect("valid fixture ID"),
    };
    state
        .writer(&instance, &ready.session_id, &ready.agent_id)
        .acquired(&tx, Path::new("/p"));
    let [Event::AgentMetadataSetRequest(set)]: [Event; 1] =
        drain(&rx).try_into().expect("exactly one emitted event")
    else {
        panic!("receipt");
    };
    let mut requests = Vec::new();
    for _ in 0..2 {
        state.unload(&ready.agent_id);
        state.restore(&instance, &set);
        state
            .ready(&tx, &instance, ready.clone())
            .expect("settle advisory protocol step");
        let [Event::ExtPassiveContextAppendRequest(req)]: [Event; 1] =
            drain(&rx).try_into().expect("exactly one emitted event")
        else {
            panic!("append");
        };
        requests.push(req);
        state
            .expire(&tx, state.deadline().expect("pending advisory"))
            .expect("settle advisory protocol step");
        assert!(matches!(
            drain(&rx).as_slice(),
            [Event::ExtensionContextReady(_)]
        ));
    }
    assert_eq!(requests[0], requests[1]);
}

/// Losing the live append acknowledgement leaves the receipt available to
/// retry after owner reload, with the same identity and bytes.
#[test]
fn live_release_and_reload_append_the_same_notice() {
    let (out, rx) = mpsc::channel();
    let tx = Output::channel(out);
    let mut state = LockReceipts::default();
    let instance = "shell".parse().expect("valid fixture ID");
    let ready = ExtensionContextReady {
        agent_id: "owner".parse().expect("valid fixture ID"),
        session_id: "test".parse().expect("valid fixture ID"),
        agent_initialization_id: "load".parse().expect("valid fixture ID"),
    };
    let path = Path::new("/test/project");
    state
        .writer(&instance, &ready.session_id, &ready.agent_id)
        .acquired(&tx, path);
    let [Event::AgentMetadataSetRequest(set)]: [Event; 1] =
        drain(&rx).try_into().expect("exactly one receipt")
    else {
        panic!("receipt");
    };
    state.lost(
        &tx,
        &instance,
        &ready.session_id,
        &ready.agent_id,
        vec![path.to_owned()],
    );
    let [Event::ExtPassiveContextAppendRequest(live)]: [Event; 1] =
        drain(&rx).try_into().expect("exactly one live append")
    else {
        panic!("live append");
    };

    state.unload(&ready.agent_id);
    state.restore(&instance, &set);
    state.ready(&tx, &instance, ready).expect("replay receipt");
    let [Event::ExtPassiveContextAppendRequest(replay)]: [Event; 1] =
        drain(&rx).try_into().expect("exactly one replay append")
    else {
        panic!("replay append");
    };
    assert_eq!(live, replay);
}
