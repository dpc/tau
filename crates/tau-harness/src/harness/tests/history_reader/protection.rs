//! Adversarial callback order at the history lifecycle boundary. These are
//! consumer-side safety probes, not a claim every order is emitted today.

use super::*;

#[derive(Clone, Copy, Debug)]
enum Step {
    Replace,
    Enter,
    Reaction,
    Discovery,
    Preparation,
    OldReaction,
    OldDiscovery,
    OldAbandon,
}

/// Insert one old callback at every cut around replacement, reaction
/// entry and all orders of four releases (two nested preparations).
#[test]
fn bounded_history_protection() {
    use Step::*;
    let td = TempDir::new().expect("root");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let agent = prepared_roster_agent(&mut h, "pinned-history");
    let load = tau_proto::SessionAgentLoaded {
        main: false,
        session_id: "s1".parse().expect("session"),
        agent_id: agent.clone(),
        agent_initialization_id: "current-init".parse().expect("initialization"),
        ephemeral: false,
    };
    let old = tau_proto::SessionAgentLoaded {
        agent_initialization_id: "old-init".parse().expect("initialization"),
        ..load.clone()
    };
    let prefix = h
        .session_runtime
        .agent_store
        .agent_history_prefix(&agent)
        .expect("capture")
        .expect("written");
    let mut count = 0;
    for reaction in 0..4 {
        for discovery in 0..4 {
            if reaction == discovery {
                continue;
            }
            // Two different preparations are indistinguishable; both releases
            // must be observed before eligibility.
            let mut base = vec![
                Replace,
                Enter,
                Preparation,
                Preparation,
                Preparation,
                Preparation,
            ];
            base[reaction + 2] = Reaction;
            base[discovery + 2] = Discovery;
            for stale in [OldReaction, OldDiscovery, OldAbandon] {
                for at in 0..=base.len() {
                    let mut trace = base.clone();
                    trace.insert(at, stale);
                    // Reset residency on the same immutable journal. Every run
                    // ends with all pins released; no worker or queued
                    // callback.
                    h.session_runtime
                        .agent_store
                        .install_agent_history_prefix(prefix.prefetch().expect("read"))
                        .expect("restore");
                    check_replacement(&mut h, &old, &load, &trace);
                    count += 1;
                }
            }
        }
    }
    assert_eq!(count, 252);
}

fn check_replacement(
    h: &mut Harness,
    old: &tau_proto::SessionAgentLoaded,
    new: &tau_proto::SessionAgentLoaded,
    trace: &[Step],
) {
    let agent = &old.agent_id;
    h.begin_history_preparation(agent);
    h.begin_history_preparation(agent);
    h.begin_history_load(old);
    if !trace.iter().any(|step| matches!(step, Step::OldAbandon)) {
        h.enter_history_load_reaction(old);
    }
    let mut replaced = false;
    let mut entered = false;
    let mut remaining = 4;
    for (index, action) in trace.iter().enumerate() {
        match action {
            Step::Replace => {
                h.begin_history_load(new);
                replaced = true;
            }
            Step::Enter => {
                h.enter_history_load_reaction(new);
                entered = true;
            }
            Step::Reaction => {
                h.finish_history_load_reaction(new);
                remaining -= 1;
            }
            Step::Discovery => {
                h.finish_history_discovery(&discovery(new));
                remaining -= 1;
            }
            Step::Preparation => {
                h.finish_history_preparation(agent);
                remaining -= 1;
            }
            Step::OldReaction => h.finish_history_load_reaction(old),
            Step::OldDiscovery => h.finish_history_discovery(&discovery(old)),
            Step::OldAbandon => h.abandon_retired_history_load(agent, &old.agent_initialization_id),
        }
        if replaced {
            assert_eq!(
                h.history_load_is_pending(agent),
                !entered,
                "{trace:?} step={index}"
            );
        }
        // Do not add an explicit sweep: the last release must suffice.
        assert_eq!(
            h.session_runtime
                .agent_store
                .agent_history_is_evicted(agent),
            remaining == 0,
            "{trace:?} step={index}"
        );
    }
}

/// An already successful physical read can outlive its logical subscription.
/// Deliver it while a replacement with the same extension name has both a
/// pinned merge suffix and a Ready receipt waiting for its own completion.
#[test]
fn bounded_history_disconnected_read_vs_replacement_ready() {
    let td = TempDir::new().expect("root");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let agent = cold_agent(&mut h);
    let cut = ReadCut::install(&mut h);
    connect_handshaking_tool(&mut h, "old-tool");
    let old = crate::test_connection_id("old-tool");
    subscribe_late_extension(&mut h, &old);
    cut.wait();
    h.handle_extension_message(&old, HarnessInputMessage::Ready(Default::default()))
        .expect("old Ready");
    let stale = cut.receive();
    assert!(matches!(stale.result, Ok(Some(_))));
    h.handle_disconnect(&old);
    assert_eq!(h.history_request_pin(&agent), None);

    let sink = connect_handshaking_tool(&mut h, "new-tool");
    let new = crate::test_connection_id("new-tool");
    h.extensions
        .entries
        .get_mut(&new)
        .expect("replacement")
        .name = crate::test_extension_name("old-tool");
    subscribe_late_extension(&mut h, &new);
    cut.wait();
    h.handle_extension_message(&new, HarnessInputMessage::Ready(Default::default()))
        .expect("new Ready");
    let pin = h.history_request_pin(&agent).expect("replacement request");
    h.begin_history_preparation(&agent);
    h.publish_event(None, metadata(&agent, "while waiting"));
    assert_eq!(
        h.session_runtime
            .persistence_owner
            .as_ref()
            .expect("owner")
            .wait_for_latest_durability_for_test(Duration::from_secs(2)),
        tau_core::DurabilityBarrierOutcome::Durable
    );
    h.complete_history_read(stale);
    assert!(
        h.session_runtime
            .agent_store
            .agent_history_is_evicted(&agent),
        "no stale install under preparation"
    );
    assert!(h.extensions.ready_received.contains(&new));
    assert_eq!(
        h.extensions.entries[&new].state,
        path_crate_extension::ExtensionState::Handshaking
    );
    assert!(replay_boundaries(&sink).is_empty());
    h.finish_history_preparation(&agent);
    assert_eq!(h.history_request_pin(&agent), Some(pin));
    assert_eq!(
        h.session_runtime
            .agent_store
            .agent_history_pin_usage(&agent, pin)
            .expect("suffix")
            .1,
        1
    );
    cut.finish(&mut h);
    assert_eq!(
        h.extensions.entries[&new].state,
        path_crate_extension::ExtensionState::Ready
    );
    assert_eq!(h.history_request_pin(&agent), None);
    assert_eq!(replay_boundaries(&sink).len(), 1);
    assert!(
        h.session_runtime
            .agent_store
            .agent_history_pin_usage(&agent, pin)
            .is_err()
    );
    assert!(h.runtime_io.publication.pending_error.is_none());
}
