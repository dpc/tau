//! Native admission resolves existing ownership before explicit prefix denials.
use std::time::Instant;

use ChannelRouteOperation as Op;
use ChannelRouteOutcome as Out;

use super::*;

fn rules(h: &Harness) -> serde_json::Value {
    let mut list: serde_json::Value = h
        .list_channel_routes(Instant::now())
        .deserialized()
        .expect("route list");
    list["assignments"].take()
}

#[test]
fn native_denial_counts_attempts_and_preserves_live_and_retained_owners() {
    let dir = TempDir::new().expect("state directory");
    let mut h = quiet_provider_harness(dir.path()).expect("launch harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("load main").expect("main");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let sink = connect(&mut h);
    let parent = resource(&main, &["infra"], RouteLifetime::Stable);
    let child = resource(&main, &["infra", "builds"], RouteLifetime::Stable);
    let occurrence = |id: &str| NativeOccurrence {
        message_id: tau_proto::MessageFactId::new(id),
        namespace: [4; 32],
        content: [1; 32],
    };
    let admit = |id| Op::Admit {
        occurrence: occurrence(id),
        resource: child.clone(),
    };
    let probe = |id| Op::Reconcile {
        occurrence: occurrence(id),
        resource: child.clone(),
    };
    for r in [&parent, &child] {
        assert_eq!(
            rpc(
                &mut h,
                &sink,
                Op::Advertise {
                    resource: r.clone()
                }
            ),
            Out::Updated
        );
    }
    let list: serde_json::Value = h
        .list_channel_routes(Instant::now())
        .deserialized()
        .expect("route list");
    assert_eq!(
        list["resources"],
        serde_json::json!(["!bridge/infra", "!bridge/infra/builds"])
    );
    control(
        &mut h,
        &main,
        serde_json::json!({"operation":"forward","source":child.locator,"target":worker,"purpose":"Build reports"}),
    );
    control(
        &mut h,
        &main,
        serde_json::json!({"operation":"deny","source":parent.locator}),
    );
    assert_eq!(rpc(&mut h, &sink, probe("native-42")), Out::Unknown);
    let pin = rpc(&mut h, &sink, admit("native-42"));
    assert_eq!(rpc(&mut h, &sink, probe("native-42")), pin);
    assert_eq!(rpc(&mut h, &sink, admit("native-42")), pin);
    let Out::Reconciled {
        endpoint,
        connection,
        owner,
    } = &pin
    else {
        panic!("child exception")
    };
    assert_eq!(endpoint.member.agent, worker);
    control(
        &mut h,
        &main,
        serde_json::json!({"operation":"deny","source":child.locator}),
    );
    assert_eq!(rpc(&mut h, &sink, admit("native-42")), pin);
    assert_eq!(
        publish(
            &mut h,
            &sink,
            &child,
            connection,
            endpoint,
            Some(owner.pin())
        ),
        tau_proto::MessageAcceptanceOutcome::Accepted { duplicate: false }
    );
    let retained = rpc(&mut h, &sink, probe("native-42"));
    assert_eq!(retained, rpc(&mut h, &sink, admit("native-42")));
    let Out::Reconciled {
        endpoint,
        owner: ReconciledOwner::Retained { .. },
        ..
    } = retained
    else {
        panic!("retained owner")
    };
    assert_eq!(endpoint.member.agent, worker);
    assert_eq!(rpc(&mut h, &sink, admit("blocked")), Out::Denied);
    assert_eq!(rules(&h)[1]["source"], "!bridge/infra/builds");
    assert_eq!(rules(&h)[1]["stats"]["hits"], 1);
    control(
        &mut h,
        &main,
        serde_json::json!({"operation":"delete","source":child.locator.message_address()}),
    );
    assert_eq!(
        rpc(
            &mut h,
            &sink,
            Op::SelectFresh {
                resource: child.clone()
            }
        ),
        Out::Inactive
    );
    assert_eq!(rpc(&mut h, &sink, probe("noise")), Out::Unknown);
    let bridge = crate::test_connection_id("bridge");
    h.runtime_io
        .bus
        .set_protocol_version(&bridge, tau_proto::ProtocolVersion::new(29, 41));
    assert!(matches!(
        rpc(&mut h, &sink, admit("noise")),
        Out::Rejected { .. }
    ));
    assert!(matches!(
        rpc(&mut h, &sink, probe("native-42")),
        Out::Rejected { .. }
    ));
    h.runtime_io
        .bus
        .set_protocol_version(&bridge, tau_proto::PROTOCOL_VERSION);
    assert_eq!(rpc(&mut h, &sink, admit("noise")), Out::Denied);
    let rule = &rules(&h)[0];
    assert_eq!(rule["operation"], "deny");
    assert_eq!(rule["stats"]["hits"], 1);
    h.shutdown().expect("flush and stop");
    drop(h);
    let mut h =
        quiet_provider_harness_with_start_reason(dir.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume");
    let sink = connect(&mut h);
    assert_eq!(rules(&h)[0]["stats"]["hits"], 0);
    assert_eq!(rpc(&mut h, &sink, admit("noise")), Out::Denied);
    control(
        &mut h,
        &main,
        serde_json::json!({"operation":"delete","source":parent.locator,"generation":"stale"}),
    );
    assert_eq!(rules(&h)[0]["stats"]["hits"], 1);
    // No advertisement after restart; delete the exact stable rule offline.
    control(
        &mut h,
        &main,
        serde_json::json!({"operation":"delete","source":parent.locator,"generation":rule["generation"]}),
    );
    assert!(
        matches!(rpc(&mut h,&sink,admit("noise")),Out::Reconciled{endpoint,..} if endpoint.member.agent==main)
    );
}
