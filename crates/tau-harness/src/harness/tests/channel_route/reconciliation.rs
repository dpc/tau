use std::time::{Duration, Instant};

use tau_proto::MessageAcceptanceOutcome as Accepted;

use super::*;

/// Dropping a selection result, clearing policy and losing an ACK never sends a
/// second create. A cold miss, including a selected-but-uncommitted input,
/// remains indeterminate until the native source proves first use separately.
#[test]
fn reconciled_create_keeps_owner_through_clear_and_cold_retry() {
    let dir = TempDir::new().expect("state directory");
    let mut h = quiet_provider_harness(dir.path()).expect("launch harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("load main").expect("main");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let sink = connect(&mut h);
    let resource = resource(&main, &["infra"], RouteLifetime::Stable);
    let resolve = |h: &mut Harness, sink: &_, id: &str, content: u8, intent| {
        rpc(
            h,
            sink,
            ChannelRouteOperation::Reconcile {
                resource: resource.clone(),
                occurrence: NativeOccurrence {
                    message_id: tau_proto::MessageFactId::new(id),
                    namespace: [4; 32],
                    content: [content; 32],
                },
                intent,
            },
        )
    };
    use ChannelRouteOutcome as Out;
    use ReconciliationIntent::{PositivesOnly, ProvenFirst};
    assert_eq!(
        rpc(
            &mut h,
            &sink,
            ChannelRouteOperation::Advertise {
                resource: resource.clone()
            }
        ),
        Out::Updated
    );
    control(
        &mut h,
        &main,
        serde_json::json!({"operation":"assign","purpose":"Triage incoming reports","source":resource.locator,"target":worker}),
    );
    let Out::Assigned { generation, .. } = rpc(
        &mut h,
        &sink,
        ChannelRouteOperation::SelectFresh {
            resource: resource.clone(),
        },
    ) else {
        panic!("assignment")
    };
    assert_eq!(
        resolve(&mut h, &sink, "native-42", 1, PositivesOnly),
        Out::Unknown
    );
    let selection = resolve(&mut h, &sink, "native-42", 1, ProvenFirst);
    let Out::Reconciled {
        ref endpoint,
        ref owner,
        ref connection,
        ..
    } = selection
    else {
        panic!("selection: {selection:?}")
    };
    assert_eq!(endpoint.member.agent, worker);
    control(
        &mut h,
        &main,
        serde_json::json!({"operation":"clear","generation":generation}),
    );
    assert_eq!(
        resolve(&mut h, &sink, "native-42", 1, PositivesOnly),
        selection
    );
    assert!(matches!(
        resolve(&mut h, &sink, "native-42", 2, ProvenFirst),
        Out::Rejected { .. }
    ));
    control(
        &mut h,
        &main,
        serde_json::json!({"operation":"forward","purpose":"New shift","source":resource.locator,"target":worker}),
    );
    assert_eq!(
        publish(
            &mut h,
            &sink,
            &resource,
            connection,
            endpoint,
            Some(owner.pin())
        ),
        Accepted::Accepted { duplicate: false }
    );
    let rows: serde_json::Value = h
        .list_channel_routes(Instant::now())
        .deserialized()
        .expect("route list");
    let replacement = &rows["assignments"][0];
    assert_eq!(replacement["stats"]["hits"], 0);
    control(
        &mut h,
        &main,
        serde_json::json!({"operation":"clear","generation":replacement["generation"]}),
    );
    // A saved member can bring its own session's marked occurrence. Seed the
    // imported journal directly, then run the ordinary resident-history
    // handoff.
    let mut foreign = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(worker.as_str())
        .expect("worker journal")
        .into_iter()
        .find_map(|r| match r.event {
            Event::MessageDelivered(m) if m.message_id.as_str() == "native-42" => Some(m),
            _ => None,
        })
        .expect("base");
    let foreign_member =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    foreign.agent_id = tau_proto::MessageAgentTarget::new(foreign_member.as_str());
    let b = foreign.native_binding.as_mut().expect("bound occurrence");
    b.session = "another-session".parse().expect("foreign session");
    b.member = RouteMember {
        agent: foreign_member.clone(),
        creation: h
            .session_runtime
            .agent_store
            .loaded_agent_creation_record(&foreign_member)
            .expect("foreign creation")
            .observation_id,
    };
    h.session_runtime
        .agent_store
        .append_agent_message_fact_at(
            foreign_member.as_str(),
            None,
            Event::MessageDelivered(foreign),
            tau_proto::UnixMicros::now(),
        )
        .expect("seed imported fact");
    // The real load handoff pins the whole journal. This test seeded it after
    // the normal creation handoff, which may already have evicted a prefix.
    let store = &mut h.session_runtime.agent_store;
    if store.agent_history_is_evicted(&foreign_member) {
        let prefix = store
            .agent_history_prefix(&foreign_member)
            .expect("capture prefix")
            .expect("evicted durable prefix");
        store
            .install_agent_history_prefix(prefix.prefetch().expect("read prefix"))
            .expect("resident import");
    }
    h.observe_imported_native_history(&foreign_member);
    assert!(matches!(
        resolve(&mut h, &sink, "native-42", 1, PositivesOnly),
        Out::Reconciled {
            owner: ReconciledOwner::Retained { .. },
            ..
        }
    ));
    assert!(matches!(
        resolve(&mut h, &sink, "lost-selection", 1, ProvenFirst),
        Out::Reconciled { .. }
    ));
    h.shutdown().expect("flush and stop");
    drop(h);
    let mut h =
        quiet_provider_harness_with_start_reason(dir.path(), tau_proto::SessionStartReason::Resume)
            .expect("fixture");
    let sink = connect(&mut h);
    assert_eq!(
        resolve(&mut h, &sink, "lost-selection", 1, PositivesOnly),
        Out::Unknown
    );
    let Out::Reconciled {
        endpoint: new_endpoint,
        connection: new_connection,
        owner: new_owner,
    } = resolve(&mut h, &sink, "genuinely-new", 1, ProvenFirst)
    else {
        panic!("first after clean native boundary")
    };
    assert_eq!(new_endpoint.member.agent, main);
    assert_eq!(
        publish_id(
            &mut h,
            &sink,
            &resource,
            &new_connection,
            &new_endpoint,
            Some(new_owner.pin()),
            tau_proto::MessageFactId::new("genuinely-new")
        ),
        Accepted::Accepted { duplicate: false }
    );
    assert!(matches!(
        resolve(&mut h, &sink, "native-42", 2, PositivesOnly),
        Out::Rejected { .. }
    ));
    let Out::Reconciled {
        endpoint,
        connection,
        owner: owner @ ReconciledOwner::Retained { .. },
        ..
    } = resolve(&mut h, &sink, "native-42", 1, PositivesOnly)
    else {
        panic!("cold retained owner")
    };
    assert_eq!(endpoint.member.agent, worker);
    assert_eq!(
        publish(
            &mut h,
            &sink,
            &resource,
            &connection,
            &endpoint,
            Some(owner.pin())
        ),
        Accepted::Accepted { duplicate: true }
    );
    let agents_dir = h.session_runtime.state_dir.join("agents");
    h.shutdown().expect("flush and stop");
    drop(h);
    let snapshot =
        tau_core::AgentJournalSnapshot::capture(&agents_dir, [main.clone(), worker.clone()])
            .expect("fixture");
    for (target, count) in [(main, 0), (worker, 1)] {
        assert_eq!(snapshot.records(&target).expect("fixture").map(|r| r.expect("journal record"))
            .filter(|r| matches!(&r.event,Event::MessageDelivered(m) if m.message_id.as_str()=="native-42")).count(),count);
    }
}

/// Installation-local IDs remain distinct public message references on the same
/// recipient. Reusing another installation's fingerprint cannot recover its
/// pin.
#[test]
fn installation_local_ids_remain_distinct_and_resource_bound() {
    let dir = TempDir::new().expect("state directory");
    let mut h = quiet_provider_harness(dir.path()).expect("launch harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("load main").expect("main");
    let sink = connect(&mut h);
    let a = resource(&main, &["chat"], RouteLifetime::Stable);
    let mut b = a.clone();
    b.scope = NativeScope::new(
        vec!["other-tenant".into()],
        vec!["chat".into()],
        RouteLifetime::Stable,
    )
    .expect("fixture");
    let oa = NativeOccurrence::scoped([1; 32], "42", [9; 32]);
    let ob = NativeOccurrence::scoped([2; 32], "42", [9; 32]);
    let resolve = |h: &mut Harness, r: &RouteResource, o: &NativeOccurrence, intent| {
        rpc(
            h,
            &sink,
            ChannelRouteOperation::Reconcile {
                resource: r.clone(),
                occurrence: o.clone(),
                intent,
            },
        )
    };
    for (r, o) in [(&a, &oa), (&b, &ob)] {
        let ChannelRouteOutcome::Reconciled {
            endpoint,
            connection,
            owner,
        } = resolve(&mut h, r, o, ReconciliationIntent::ProvenFirst)
        else {
            panic!("first in tenant")
        };
        assert_eq!(
            publish_id(
                &mut h,
                &sink,
                r,
                &connection,
                &endpoint,
                Some(owner.pin()),
                o.message_id.clone()
            ),
            Accepted::Accepted { duplicate: false }
        );
    }
    assert_eq!(
        resolve(&mut h, &b, &oa, ReconciliationIntent::PositivesOnly),
        ChannelRouteOutcome::Unknown
    );
    assert_eq!(
        resolve(&mut h, &a, &ob, ReconciliationIntent::PositivesOnly),
        ChannelRouteOutcome::Unknown
    );
    for (r, o) in [(&a, &oa), (&b, &ob)] {
        let ChannelRouteOutcome::Reconciled {
            endpoint,
            connection,
            owner: owner @ ReconciledOwner::Retained { .. },
        } = resolve(&mut h, r, o, ReconciliationIntent::PositivesOnly)
        else {
            panic!("unique retained")
        };
        assert_eq!(
            publish_id(
                &mut h,
                &sink,
                r,
                &connection,
                &endpoint,
                Some(owner.pin()),
                o.message_id.clone()
            ),
            Accepted::Accepted { duplicate: true }
        );
    }
}

mod migration;

/// A known positive remains verifiable when the per-publisher evidence budget
/// fills. Vacating the original live connection frees slots without making its
/// selected-but-uncommitted keys fresh again.
#[test]
fn capacity_and_retirement_preserve_known_outcomes() {
    let dir = TempDir::new().expect("state directory");
    let mut h = quiet_provider_harness(dir.path()).expect("launch harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("load main").expect("main");
    let sink = connect(&mut h);
    let lane = resource(&main, &["chat"], RouteLifetime::Stable);
    let resolve = |h: &mut Harness, id: &str| {
        rpc(
            h,
            &sink,
            ChannelRouteOperation::Reconcile {
                resource: lane.clone(),
                occurrence: NativeOccurrence {
                    message_id: tau_proto::MessageFactId::new(id),
                    namespace: [2; 32],
                    content: [1; 32],
                },
                intent: ReconciliationIntent::ProvenFirst,
            },
        )
    };
    let ChannelRouteOutcome::Reconciled {
        endpoint,
        connection,
        owner,
    } = resolve(&mut h, "native-42")
    else {
        panic!("first")
    };
    assert_eq!(
        publish(
            &mut h,
            &sink,
            &lane,
            &connection,
            &endpoint,
            Some(owner.pin())
        ),
        Accepted::Accepted { duplicate: false }
    );
    for i in 0..1024 {
        assert!(matches!(
            resolve(&mut h, &format!("pending-{i}")),
            ChannelRouteOutcome::Reconciled { .. }
        ));
    }
    assert_eq!(resolve(&mut h, "new"), ChannelRouteOutcome::Unknown);
    h.extensions.channel_routes.disconnect(&connection);
    assert_eq!(resolve(&mut h, "pending-0"), ChannelRouteOutcome::Unknown);
    assert!(matches!(
        resolve(&mut h, "new"),
        ChannelRouteOutcome::Reconciled { .. }
    ));
    let mut m = tau_proto::MessageDelivered::new(
        tau_proto::MessagePublisherId::parse("bridge").expect("fixture"),
        tau_proto::MessageAgentTarget::new("absent"),
        tau_proto::MessageFactId::new("first"),
        tau_proto::MessageParty {
            stable_id: "native".into(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "older fact",
    );
    for i in 0..65536 {
        m.message_id = tau_proto::MessageFactId::new(format!("old-{i}"));
        h.observe_session_native_blocker(&Event::MessageDelivered(m.clone()));
    }
    assert!(matches!(
        resolve(&mut h, "another"),
        ChannelRouteOutcome::Reconciled { .. }
    ));
    let ChannelRouteOutcome::Reconciled {
        endpoint,
        connection,
        owner: owner @ ReconciledOwner::Retained { .. },
    } = resolve(&mut h, "native-42")
    else {
        panic!("known positive at capacity")
    };
    assert_eq!(
        publish(
            &mut h,
            &sink,
            &lane,
            &connection,
            &endpoint,
            Some(owner.pin())
        ),
        Accepted::Accepted { duplicate: true }
    );
    h.extensions.channel_routes.disconnect(&connection);
    assert_eq!(resolve(&mut h, "pending-0"), ChannelRouteOutcome::Unknown);
    assert_eq!(
        resolve(&mut h, "never-submitted"),
        ChannelRouteOutcome::Unknown
    );
    assert!(matches!(
        resolve(&mut h, "native-42"),
        ChannelRouteOutcome::Reconciled {
            owner: ReconciledOwner::Retained { .. },
            ..
        }
    ));
    assert!(matches!(
        rpc(
            &mut h,
            &sink,
            ChannelRouteOperation::Reconcile {
                resource: lane.clone(),
                occurrence: NativeOccurrence::scoped([3; 32], "unrelated", [1; 32]),
                intent: ReconciliationIntent::ProvenFirst
            }
        ),
        ChannelRouteOutcome::Reconciled {
            owner: ReconciledOwner::Selected { .. },
            ..
        }
    ));
    h.native_history_incomplete();
    assert_eq!(resolve(&mut h, "native-42"), ChannelRouteOutcome::Unknown);
}

/// Main membership survives runtime teardown. Its dead pins stop consuming the
/// live budget without letting a retried base move to another ordinary member.
#[test]
fn main_runtime_loss_retires_pins_without_a_membership_unload() {
    let dir = TempDir::new().expect("state dir");
    let mut h = quiet_provider_harness(dir.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("load").expect("main");
    let other =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let sink = connect(&mut h);
    let select = |h: &mut Harness, ordinary: &AgentId, id: &str| {
        rpc(
            h,
            &sink,
            ChannelRouteOperation::Reconcile {
                resource: resource(ordinary, &["native"], RouteLifetime::Stable),
                occurrence: NativeOccurrence {
                    namespace: [2; 32],
                    content: [1; 32],
                    message_id: tau_proto::MessageFactId::new(id),
                },
                intent: ReconciliationIntent::ProvenFirst,
            },
        )
    };
    for i in 0..1024 {
        assert!(matches!(
            select(&mut h, &main, &format!("pending-{i}")),
            ChannelRouteOutcome::Reconciled { .. }
        ));
    }
    assert_eq!(select(&mut h, &other, "new"), ChannelRouteOutcome::Unknown);
    h.remove_agent(&main);
    assert!(h.agent_runtime.agent_registry.roster_loaded.contains(&main));
    assert_eq!(
        select(&mut h, &other, "pending-0"),
        ChannelRouteOutcome::Unknown
    );
    assert!(
        matches!(select(&mut h,&other,"new"),ChannelRouteOutcome::Reconciled{endpoint,..} if endpoint.member.agent==other)
    );
}

/// Probes don't measure traffic. Only the fresh committed occurrence counts,
/// and a retained retry cannot extend the burst.
#[test]
fn route_stats_count_commits_and_expire_without_changing_policy() {
    let dir = TempDir::new().expect("state directory");
    let mut h = quiet_provider_harness(dir.path()).expect("launch harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("load main").expect("main");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let sink = connect(&mut h);
    let resource = resource(&main, &["infra"], RouteLifetime::Stable);
    let assign = |h: &mut Harness| {
        control(
            h,
            &main,
            serde_json::json!({"operation":"forward","purpose":"Handle reports","source":resource.locator,"target":worker}),
        );
    };
    let stats = |h: &Harness, seconds| {
        let rows: serde_json::Value = h
            .list_channel_routes(Instant::now() + Duration::from_secs(seconds))
            .deserialized()
            .expect("route list");
        rows["assignments"][0]["stats"].clone()
    };
    rpc(
        &mut h,
        &sink,
        ChannelRouteOperation::Advertise {
            resource: resource.clone(),
        },
    );
    assign(&mut h);
    for duplicate in [false, true] {
        let ChannelRouteOutcome::Reconciled {
            endpoint,
            connection,
            owner,
        } = rpc(
            &mut h,
            &sink,
            ChannelRouteOperation::Reconcile {
                resource: resource.clone(),
                occurrence: NativeOccurrence {
                    message_id: tau_proto::MessageFactId::new("native-42"),
                    namespace: [4; 32],
                    content: [1; 32],
                },
                intent: ReconciliationIntent::ProvenFirst,
            },
        )
        else {
            panic!("selection")
        };
        assert_eq!(stats(&h, 0)["hits"], u64::from(duplicate));
        assert_eq!(
            publish(
                &mut h,
                &sink,
                &resource,
                &connection,
                &endpoint,
                Some(owner.pin())
            ),
            Accepted::Accepted { duplicate }
        );
        assert_eq!(stats(&h, 0)["hits_last_minute"], 1);
    }
    let later = stats(&h, 65);
    assert_eq!(later["hits"], 1);
    assert_eq!(later["hits_last_minute"], 0);
    assert!(later["last_hit_secs_ago"].as_u64().is_some_and(|s| s >= 65));
    h.shutdown().expect("flush");
    drop(h);
    let h =
        quiet_provider_harness_with_start_reason(dir.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    assert_eq!(stats(&h, 0)["hits"], 0);
}
