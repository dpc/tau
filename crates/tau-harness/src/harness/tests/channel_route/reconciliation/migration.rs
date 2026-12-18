use super::*;

fn resolve(
    h: &mut Harness,
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    lane: &RouteResource,
    id: &str,
    ns: u8,
) -> ChannelRouteOutcome {
    rpc(
        h,
        sink,
        ChannelRouteOperation::Admit {
            resource: lane.clone(),
            occurrence: NativeOccurrence {
                message_id: tau_proto::MessageFactId::new(id),
                namespace: [ns; 32],
                content: [1; 32],
            },
        },
    )
}

fn legacy_delivery<P>(publisher: P, target: &str, id: &str) -> tau_proto::MessageDelivered<P> {
    tau_proto::MessageDelivered::new(
        publisher,
        tau_proto::MessageAgentTarget::new(target),
        tau_proto::MessageFactId::new(id),
        tau_proto::MessageParty {
            stable_id: "native".into(),
            display_name: None,
            sender_auth: None,
            sender_trust: None,
        },
        None,
        "older fact",
    )
}

fn report(h: &mut Harness, target: &str, id: &str) {
    let mut m = legacy_delivery(tau_proto::RawMessagePublisherId::new("bridge"), target, id);
    m.delivery_delay = Some(Duration::MAX);
    h.handle_extension_event_inner(
        &crate::test_connection_id("bridge"),
        Event::MessageDeliveredReported(m),
    )
    .expect("ordinary delivery");
    h.settle_message_probes(Instant::now() + Duration::from_secs(5));
}

/// A legacy publisher that never opted in cannot prove first use by inspecting
/// a different recipient. This also covers a session-only fallback with no
/// member.
#[test]
fn legacy_only_history_blocks_first_selection_live_and_cold() {
    for session_only in [false, true] {
        let dir = TempDir::new().expect("state directory");
        let mut h = quiet_provider_harness(dir.path()).expect("launch harness");
        configure_main_role(&mut h, "engineer");
        let main = h.ensure_main_agent().expect("load main").expect("main");
        let sink = connect(&mut h);
        let lane = resource(&main, &["chat"], RouteLifetime::Stable);
        let target = if session_only {
            "absent"
        } else {
            main.as_str()
        };
        report(&mut h, target, "legacy");
        assert_eq!(
            h.session_runtime
                .persistence_owner
                .as_ref()
                .expect("durable owner")
                .wait_for_latest_durability_for_test(Duration::from_secs(5)),
            tau_core::DurabilityBarrierOutcome::Durable
        );
        if !session_only {
            // Match the real load handoff, which presents a complete resident
            // history. Main's startup may already have evicted a prefix.
            let store = &mut h.session_runtime.agent_store;
            if store.agent_history_is_evicted(&main) {
                let prefix = store
                    .agent_history_prefix(&main)
                    .expect("capture prefix")
                    .expect("evicted durable prefix");
                store
                    .install_agent_history_prefix(prefix.prefetch().expect("read prefix"))
                    .expect("resident import");
            }
            // Importing the same history and then evicting it must neither
            // double-count the legacy delivery nor make its key look fresh.
            h.observe_imported_native_history(&main);
            h.session_runtime
                .agent_store
                .evict_agent_history(&main, None)
                .expect("evict written prefix");
            assert!(
                h.session_runtime
                    .agent_store
                    .agent_history_is_evicted(&main)
            );
        }
        let resolve = |h: &mut Harness, sink: &_, id: &str, ns| resolve(h, sink, &lane, id, ns);
        let check = |h: &mut Harness, sink: &_, new_id: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match resolve(h, sink, new_id, 1) {
                    ChannelRouteOutcome::Reconciled {
                        owner: ReconciledOwner::Selected { .. },
                        ..
                    } => break,
                    ChannelRouteOutcome::Unknown if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(1))
                    }
                    other => panic!(
                        "unrelated input after backfill: {other:?}, session_only={session_only}"
                    ),
                }
            }
            for ns in [1, 2] {
                for key in ["legacy", "during-read"] {
                    assert_eq!(resolve(h, sink, key, ns), ChannelRouteOutcome::Unknown);
                }
            }
        };
        assert_eq!(
            resolve(&mut h, &sink, "legacy", 1),
            ChannelRouteOutcome::Unknown
        );
        report(&mut h, target, "during-read");
        check(&mut h, &sink, "new-live");
        h.shutdown().expect("flush and stop");
        drop(h);
        let mut h = quiet_provider_harness_with_start_reason(
            dir.path(),
            tau_proto::SessionStartReason::Resume,
        )
        .expect("fixture");
        let sink = connect(&mut h);
        check(&mut h, &sink, "new-cold");
        assert!(matches!(
            resolve(&mut h, &sink, "new-live", 1),
            ChannelRouteOutcome::Reconciled {
                owner: ReconciledOwner::Selected { .. },
                ..
            }
        ));
    }
}

/// Wait for the actual single-flight result, so Unknown during I/O cannot
/// accidentally satisfy assertions about the completed cut.
fn settled(
    h: &mut Harness,
    sink: &Arc<Mutex<Vec<RoutedFrame>>>,
    lane: &RouteResource,
    id: &str,
) -> ChannelRouteOutcome {
    let publisher = tau_proto::MessagePublisherId::parse("bridge").expect("publisher");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let result = resolve(h, sink, lane, id, 1);
        if !h.native_backfill_outstanding(&publisher) {
            return result;
        }
        assert!(Instant::now() < deadline, "backfill did not settle");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The worker's complete-written prefix may end before a delivery already
/// accepted on the runtime loop. Flushing later does not rescan on retry.
#[test]
fn uncovered_accepted_delivery_stays_indeterminate_after_writeback() {
    let dir = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(dir.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("load").expect("main");
    let sink = connect(&mut h);
    let lane = resource(&main, &["chat"], RouteLifetime::Stable);
    let owner = h
        .session_runtime
        .persistence_owner
        .as_ref()
        .expect("persistence")
        .clone();
    assert_eq!(
        owner.wait_for_latest_durability_for_test(Duration::from_secs(5)),
        tau_core::DurabilityBarrierOutcome::Durable
    );
    owner.pause_frame_writes_for_test(true);
    report(&mut h, main.as_str(), "not-written");
    assert_eq!(
        resolve(&mut h, &sink, &lane, "fresh", 1),
        ChannelRouteOutcome::Unknown
    );
    owner.pause_frame_writes_for_test(false);
    assert_eq!(
        owner.wait_for_latest_durability_for_test(Duration::from_secs(5)),
        tau_core::DurabilityBarrierOutcome::Durable
    );
    assert_eq!(
        settled(&mut h, &sink, &lane, "fresh"),
        ChannelRouteOutcome::Unknown
    );
}

/// Recover a retired journal through the actual load/unload handoff. A fork
/// with the same creation and sequence must not erase an observed collision,
/// even if the earlier branch is back on disk before enrollment.
#[test]
fn retired_snapshot_requires_agreement_with_every_imported_branch() {
    use crate::harness::tests::{agent_unload, agent_unload_storage, history_reader};
    #[derive(Clone, Copy, PartialEq)]
    enum Replacement {
        None,
        ChangedKey,
        Marked,
    }
    for fork in [
        Replacement::None,
        Replacement::ChangedKey,
        Replacement::Marked,
    ] {
        let dir = TempDir::new().expect("state");
        let mut h = quiet_provider_harness(dir.path()).expect("harness");
        configure_main_role(&mut h, "engineer");
        let main = h.ensure_main_agent().expect("load").expect("main");
        let worker =
            h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
        let sink = connect(&mut h);
        let op = agent_unload_storage::connect_operator(&mut h);
        let lane = resource(&main, &["chat"], RouteLifetime::Stable);
        // Seed an undelayed canonical record without waking the unload target.
        let message = legacy_delivery(
            tau_proto::MessagePublisherId::parse("bridge").expect("publisher"),
            worker.as_str(),
            "fork-a",
        );
        h.persist_message_fact_record(
            None,
            &Event::MessageDelivered(message),
            tau_proto::UnixMicros::now(),
            None,
        )
        .expect("canonical record");
        let unload = |h: &mut Harness, id: &str| {
            let mut req = agent_unload::request(worker.clone());
            req.request_id = id.into();
            agent_unload_storage::request_unload(h, &req);
            assert_eq!(
                agent_unload::directed_outcome(&op, &req),
                Some(tau_proto::UnloadSessionAgentOutcome::Unloaded)
            );
            agent_unload_storage::await_cold_storage(h, &worker);
            assert!(
                !h.session_runtime
                    .agent_store
                    .has_managed_persistence_lease(&worker)
            );
        };
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(worker.as_str())
            .expect("original branch");
        unload(&mut h, "release-a");
        if fork != Replacement::None {
            let path = h
                .session_runtime
                .agent_store
                .agents_dir()
                .join(worker.as_str())
                .join("events.cbor");
            let branch_a = std::fs::read(&path).expect("retired journal");
            let branch_b = if fork == Replacement::Marked {
                mark_historical_record(
                    records,
                    &worker,
                    &h.session_runtime.current_session_id,
                    &lane,
                )
            } else {
                let mut branch_b = branch_a.clone();
                let offset = branch_b
                    .windows(6)
                    .position(|s| s == b"fork-a")
                    .expect("base ID");
                branch_b[offset + 5] = b'b';
                branch_b
            };
            std::fs::write(&path, branch_b).expect("install fork preserving creation and sequence");
            history_reader::reload_runtime_with_incarnation(&mut h, &worker, 9000);
            agent_unload_storage::drive_storage_until(&mut h, |h| !h.has_retired_agent(&worker));
            assert!(
                h.agent_runtime
                    .agent_registry
                    .roster_loaded
                    .contains(&worker)
            );
            if fork == Replacement::Marked {
                // A genuinely marked suffix can be retained; the rewritten
                // legacy record, with identical key/seq/observation, cannot.
                assert!(matches!(
                    settled(&mut h, &sink, &lane, "independent"),
                    ChannelRouteOutcome::Reconciled {
                        owner: ReconciledOwner::Retained { .. },
                        ..
                    }
                ));
                assert_eq!(
                    resolve(&mut h, &sink, &lane, "fork-a", 1),
                    ChannelRouteOutcome::Unknown
                );
                continue;
            }
            unload(&mut h, "release-b");
            std::fs::write(path, branch_a).expect("restore earlier journal");
        }
        let result = settled(&mut h, &sink, &lane, "fork-b");
        if fork == Replacement::ChangedKey {
            assert_eq!(result, ChannelRouteOutcome::Unknown);
        } else {
            assert!(matches!(
                result,
                ChannelRouteOutcome::Reconciled {
                    owner: ReconciledOwner::Selected { .. },
                    ..
                }
            ));
        }
        assert_eq!(
            settled(&mut h, &sink, &lane, "fork-a"),
            ChannelRouteOutcome::Unknown
        );
    }
}

/// Encode a valid alternate journal with the same legacy occurrence now
/// claiming a binding, plus a separate genuinely marked positive control.
fn mark_historical_record(
    mut records: Vec<tau_core::PersistedAgentEvent>,
    worker: &AgentId,
    session: &tau_proto::SessionId,
    lane: &RouteResource,
) -> Vec<u8> {
    let creation = records[0].observation_id;
    let r = records
        .iter_mut()
        .find(|r| matches!(&r.event,Event::MessageDelivered(m) if m.message_id.as_str()=="fork-a"))
        .expect("legacy");
    let Event::MessageDelivered(m) = &mut r.event else {
        unreachable!()
    };
    let mut h = blake3::Hasher::new_derive_key("tau.native-occurrence.installation.v1");
    for component in lane.scope.installation() {
        h.update(&(component.len() as u64).to_le_bytes());
        h.update(component.as_bytes());
    }
    m.native_binding = Some(NativeAcceptanceBinding {
        session: session.clone(),
        member: RouteMember {
            agent: worker.clone(),
            creation,
        },
        installation: *h.finalize().as_bytes(),
        namespace: [1; 32],
        content: [1; 32],
    });
    m.idempotent_acceptance = true;
    let mut suffix = r.clone();
    suffix.seq = tau_core::PersistedAgentEventSeq::new(records.len() as u64);
    suffix.observation_id = tau_proto::ObservationId::random();
    let Event::MessageDelivered(m) = &mut suffix.event else {
        unreachable!()
    };
    m.message_id = tau_proto::MessageFactId::new("independent");
    records.push(suffix);
    encode_records(records)
}

fn encode_records(records: Vec<tau_core::PersistedAgentEvent>) -> Vec<u8> {
    let mut bytes = Vec::new();
    for r in records {
        let mut frame = Vec::new();
        ciborium::into_writer(&r, &mut frame).expect("encode");
        bytes.extend_from_slice(&(frame.len() as u64).to_le_bytes());
        bytes.extend(frame);
    }
    bytes
}

/// An unloaded worker still vetoes duplicate native deliveries on a cold start.
/// Changing writer provenance alone invalidates both the restore and a later
/// backfill cut, even when the delivery ID and observation still match.
#[test]
fn retired_native_collision_requires_project_admission_at_both_cuts() {
    use crate::harness::tests::{agent_unload, agent_unload_storage};
    let dir = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(dir.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("load").expect("main");
    let worker =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
    let _sink = connect(&mut h);
    let lane = resource(&main, &["chat"], RouteLifetime::Stable);
    h.persist_message_fact_record(
        None,
        &Event::MessageDelivered(legacy_delivery(
            tau_proto::MessagePublisherId::parse("bridge").expect("publisher"),
            worker.as_str(),
            "retired-key",
        )),
        tau_proto::UnixMicros::now(),
        None,
    )
    .expect("canonical delivery");
    let op = agent_unload_storage::connect_operator(&mut h);
    let req = agent_unload::request(worker.clone());
    agent_unload_storage::request_unload(&mut h, &req);
    assert_eq!(
        agent_unload::directed_outcome(&op, &req),
        Some(tau_proto::UnloadSessionAgentOutcome::Unloaded)
    );
    agent_unload_storage::await_cold_storage(&mut h, &worker);
    let agents = h.session_runtime.agent_store.agents_dir().to_owned();
    h.shutdown().expect("flush");
    drop(h);
    let path = agents.join(worker.as_str()).join("events.cbor");
    let snapshot = tau_core::AgentJournalSnapshot::capture(&agents, [worker.clone()])
        .expect("journal snapshot");
    let mut records: Vec<_> = snapshot
        .records(&worker)
        .expect("records")
        .collect::<Result<_, _>>()
        .expect("complete journal");
    drop(snapshot);
    let delivery = records
        .iter_mut()
        .find(|r| matches!(r.event, Event::MessageDelivered(_)))
        .expect("retired delivery");
    delivery
        .trace_origin
        .as_mut()
        .expect("writer stamp")
        .project_root = b"/other-project".to_vec();
    let foreign = encode_records(records);
    let resume = || {
        quiet_provider_harness_with_start_reason(dir.path(), tau_proto::SessionStartReason::Resume)
            .expect("resume")
    };
    let mut h = resume();
    let sink = connect(&mut h);
    assert_eq!(
        settled(&mut h, &sink, &lane, "retired-key"),
        ChannelRouteOutcome::Unknown
    );
    assert!(matches!(
        settled(&mut h, &sink, &lane, "fresh"),
        ChannelRouteOutcome::Reconciled {
            owner: ReconciledOwner::Selected { .. },
            ..
        }
    ));
    h.shutdown().expect("shutdown");
    drop(h);
    let mut h = resume();
    let sink = connect(&mut h);
    std::fs::write(path, foreign).expect("change only the retired delivery's writer");
    assert_eq!(
        settled(&mut h, &sink, &lane, "fresh"),
        ChannelRouteOutcome::Unknown
    );
    h.shutdown().expect("shutdown");
    drop(h);
    let mut h = resume();
    let sink = connect(&mut h);
    assert_eq!(
        resolve(&mut h, &sink, &lane, "fresh", 1),
        ChannelRouteOutcome::Unknown
    );
}

/// A complete process-local prefix vetoes its own IDs, not the publisher.
#[test]
fn ephemeral_legacy_collisions_are_key_local() {
    use crate::HarnessStorageMode::{Durable, MemoryOnly};
    for (mode, mixed) in [(Durable, false), (Durable, true), (MemoryOnly, false)] {
        let dir = TempDir::new().expect("state");
        let mut h = quiet_provider_harness_with_start_reason_and_storage_mode(
            dir.path(),
            tau_proto::SessionStartReason::Initial,
            mode,
        )
        .expect("harness");
        configure_main_role(&mut h, "engineer");
        let main = h.ensure_main_agent().expect("load").expect("main");
        let target = if mode.is_durable() {
            let context = h
                .prepare_new_agent_context("engineer", None)
                .expect("context");
            h.try_create_user_agent_with_parent(
                h.session_runtime.current_session_id.clone(),
                "engineer",
                None,
                Vec::new(),
                tau_core::AgentPersistenceMode::Ephemeral,
                context,
            )
            .expect("ephemeral worker")
        } else {
            main.clone()
        };
        let sink = connect(&mut h);
        let lane = resource(&main, &["chat"], RouteLifetime::Stable);
        report(&mut h, target.as_str(), "legacy");
        let second = match mode {
            MemoryOnly => Some("absent"),
            Durable if mixed => Some(main.as_str()),
            _ => None,
        };
        if let Some(other) = second {
            report(&mut h, other, "other");
        }
        if let Some(owner) = &h.session_runtime.persistence_owner {
            assert_eq!(
                owner.wait_for_latest_durability_for_test(Duration::from_secs(5)),
                tau_core::DurabilityBarrierOutcome::Durable
            );
        }
        let outcome = if mixed {
            settled(&mut h, &sink, &lane, "fresh")
        } else {
            // Memory alone needs neither a worker permit nor a retry.
            resolve(&mut h, &sink, &lane, "fresh", 1)
        };
        assert!(
            matches!(
                outcome,
                ChannelRouteOutcome::Reconciled {
                    owner: ReconciledOwner::Selected { .. },
                    ..
                }
            ),
            "{mode:?} {second:?}: {outcome:?}"
        );
        assert_eq!(
            resolve(&mut h, &sink, &lane, "legacy", 1),
            ChannelRouteOutcome::Unknown
        );
        if second.is_some() {
            assert_eq!(
                resolve(&mut h, &sink, &lane, "other", 1),
                ChannelRouteOutcome::Unknown
            );
        }
        assert_eq!(
            rpc(
                &mut h,
                &sink,
                ChannelRouteOperation::Reconcile {
                    resource: lane,
                    occurrence: NativeOccurrence {
                        message_id: tau_proto::MessageFactId::new("unseen"),
                        namespace: [1; 32],
                        content: [1; 32]
                    },
                }
            ),
            ChannelRouteOutcome::Unknown
        );
    }
}

/// A census without its corresponding process-local delivery proves no misses.
#[test]
fn missing_ephemeral_legacy_delivery_blocks_selection() {
    let dir = TempDir::new().expect("state");
    let mut h = quiet_provider_harness_with_start_reason_and_storage_mode(
        dir.path(),
        tau_proto::SessionStartReason::Initial,
        crate::HarnessStorageMode::MemoryOnly,
    )
    .expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("load").expect("main");
    let sink = connect(&mut h);
    let lane = resource(&main, &["chat"], RouteLifetime::Stable);
    h.observe_session_native_blocker(&Event::MessageDelivered(legacy_delivery(
        tau_proto::MessagePublisherId::parse("bridge").expect("publisher"),
        "absent",
        "missing",
    )));
    assert_eq!(
        settled(&mut h, &sink, &lane, "fresh"),
        ChannelRouteOutcome::Unknown
    );
}

/// Raw legacy IDs larger than native keys still cost hashing work. Two
/// individually affordable journals together exceed the owner-loop budget.
#[test]
fn ephemeral_hash_budget_spans_agent_and_session_history() {
    let dir = TempDir::new().expect("state");
    let mut h = quiet_provider_harness_with_start_reason_and_storage_mode(
        dir.path(),
        tau_proto::SessionStartReason::Initial,
        crate::HarnessStorageMode::MemoryOnly,
    )
    .expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("load").expect("main");
    let sink = connect(&mut h);
    let lane = resource(&main, &["chat"], RouteLifetime::Stable);
    let id = "x".repeat(512 * 1024 + 1);
    report(&mut h, main.as_str(), &id);
    report(&mut h, "absent", &id);
    assert_eq!(
        settled(&mut h, &sink, &lane, "fresh"),
        ChannelRouteOutcome::Unknown
    );
}
