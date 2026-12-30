use tau_config::provider_usage_hint::ProviderUsageHint;

use super::*;
use crate::event_log as path_crate_event_log;
use crate::harness::provider_usage_writer::ProviderUsageWriter;

fn quota_model() -> tau_proto::ProviderModelInfo {
    tau_proto::ProviderModelInfo {
        id: "chatgpt/gpt-5.6-sol".into(),
        display_name: None,
        tags: Vec::new(),
        hosted_tool_capabilities: Vec::new(),
        supported_tool_types: vec![tau_proto::ToolType::Function],
        input_modalities: Vec::new(),
        tool_result_modalities: Vec::new(),
        supports_parallel_tool_calls: true,
        default_affinity: 0,
        context_window: tau_proto::TokenCount::new(100_000),
        max_input_tokens: None,
        max_output_tokens: None,
        efforts: tau_proto::ReasoningEffortCapability::mapped(vec![
            tau_proto::NativeReasoningEffort::None,
        ]),
        verbosities: vec![tau_proto::Verbosity::Low],
        thinking_summaries: vec![tau_proto::ThinkingSummary::Off],
        supports_compaction: false,
        supports_standalone_compaction: false,
        standalone_compaction_generation_negative: false,
        standalone_compaction_threshold: None,
        cache_policy: None,
        est_uncached_input_cost_1m_usd: Default::default(),
        est_cached_input_cost_1m_usd: Default::default(),
        est_cache_write_input_cost_1m_usd: Default::default(),
        est_output_cost_1m_usd: Default::default(),
        est_cache_storage_cost_1m_token_hour_usd: None,
    }
}

fn quota_window(used_basis_points: u16) -> tau_proto::ProviderQuotaWindow {
    quota_window_for("codex", used_basis_points)
}

fn quota_window_for(limit_id: &str, used_basis_points: u16) -> tau_proto::ProviderQuotaWindow {
    tau_proto::ProviderQuotaWindow {
        key: tau_proto::ProviderQuotaWindowKey {
            limit_id: tau_proto::ProviderQuotaLimitId::parse(limit_id).expect("quota pool"),
            window_id: tau_proto::ProviderQuotaWindowId::parse("secondary").expect("window id"),
        },
        used_basis_points,
        usage_observed_at_unix_ms: tau_proto::UnixMillis::new(123_000),
        window_seconds: tau_proto::QuotaWindowSeconds::new(604_800),
        reset_at_unix_seconds: Some(tau_proto::UnixSeconds::new(700_000)),
        remaining_seconds_at_timing_anchor: Some(tau_proto::SignedSeconds::new(300_000)),
        timing_anchor_observed_at_unix_ms: Some(tau_proto::UnixMillis::new(123_000)),
        server_offset_ms: Some(tau_proto::ServerOffsetMillis::new(0)),
        server_offset_observed_at_unix_ms: Some(tau_proto::UnixMillis::new(123_000)),
    }
}

fn quota_binding() -> tau_proto::ProviderQuotaRouteBinding {
    tau_proto::ProviderQuotaRouteBinding {
        model: "chatgpt/gpt-5.6-sol".into(),
        limit_ids: vec![tau_proto::ProviderQuotaLimitId::parse("codex").expect("quota pool")],
        observed_at_unix_ms: tau_proto::UnixMillis::new(123_000),
        provenance: tau_proto::ProviderQuotaBindingProvenance::TurnEvent,
    }
}

fn quota_replace_report(epoch: &str, used_basis_points: u16) -> Event {
    Event::ProviderQuotaReplaceReported(tau_proto::ProviderQuotaReplace {
        provider: tau_proto::ProviderName::new("chatgpt"),
        profile_epoch: tau_proto::ProviderQuotaEpoch::parse(epoch).expect("epoch"),
        sequence: tau_proto::ProviderQuotaSequence::new(1),
        establishes_new_epoch: true,
        windows: vec![quota_window(used_basis_points)],
        route_bindings: vec![quota_binding()],
    })
}

/// Saved startup hints never hydrate live quota, and memory-only harnesses
/// never start a sidecar writer or create a state directory from accepted
/// reports.
#[test]
fn provider_usage_hints_stay_outside_live_and_memory_only_state() {
    let temp = TempDir::new().expect("temp dir");
    let provider = tau_proto::ProviderName::new("chatgpt");
    ProviderUsageHint::from_windows(provider.clone(), &[quota_window(1000)])
        .expect("nonempty quota")
        .write(temp.path())
        .expect("save startup hint");
    let harness = quiet_provider_harness(temp.path()).expect("persistent harness");
    assert!(harness.current_provider_quota(&provider).is_none());
    drop(harness);

    let state = temp.path().join("memory-only");
    let mut harness = echo_harness_memory_only(&state).expect("memory-only harness");
    assert!(harness.provider_runtime.usage_writer.is_none());
    harness.set_provider_models(&crate::test_connection_id("owner"), vec![quota_model()]);
    let Event::ProviderQuotaReplaceReported(replace) = quota_replace_report("memory", 1000) else {
        unreachable!();
    };
    harness.handle_provider_quota_replace(&crate::test_connection_id("owner"), replace);
    assert!(harness.current_provider_quota(&provider).is_some());
    assert!(!state.exists());
}

fn is_quota_event(event: &Event) -> bool {
    matches!(
        event,
        Event::ProviderQuotaReplaceReported(_)
            | Event::ProviderQuotaPatchReported(_)
            | Event::ProviderQuotaClearReported(_)
            | Event::HarnessProviderQuotaChanged(_)
    )
}

fn committed_quota_events(harness: &Harness) -> Vec<(Option<tau_proto::ConnectionId>, Event)> {
    let mut events = Vec::new();
    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    while let Some(entry) = harness.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        if is_quota_event(&entry.event) {
            events.push((entry.source, entry.event));
        }
    }
    events
}

fn subscribe_to_quota(harness: &mut Harness, name: &str) -> Arc<Mutex<Vec<RoutedFrame>>> {
    let events = connect_test_client(harness, name, tau_proto::ClientKind::Ui);
    let selectors = vec![EventSelector::Exact(
        tau_proto::EventName::HARNESS_PROVIDER_QUOTA_CHANGED,
    )];
    harness
        .complete_subscription(
            &crate::test_connection_id(name),
            selectors.clone(),
            selectors,
        )
        .expect("subscribe to quota");
    events
}

fn delivered_quota(
    events: &Mutex<Vec<RoutedFrame>>,
) -> Vec<tau_proto::HarnessProviderQuotaChanged> {
    events
        .lock()
        .expect("events")
        .iter()
        .filter_map(|routed| {
            let HarnessOutputMessage::Deliver(delivery) = &routed.frame else {
                return None;
            };
            let Event::HarnessProviderQuotaChanged(changed) = delivery.event.as_ref() else {
                return None;
            };
            assert_eq!(
                routed.source_id,
                Some(crate::test_connection_id(HARNESS_CONNECTION_ID))
            );
            Some(changed.clone())
        })
        .collect()
}

fn assert_committed_quota_delta(
    harness: &Harness,
    since: usize,
    expected: &[tau_proto::HarnessProviderQuotaChanged],
) {
    let source = Some(crate::test_connection_id(HARNESS_CONNECTION_ID));
    let events = committed_quota_events(harness);
    let canonical: Vec<_> = events[since..]
        .iter()
        .filter_map(|(actual_source, event)| match event {
            Event::HarnessProviderQuotaChanged(changed) => {
                assert_eq!(actual_source, &source);
                Some(changed.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(canonical, expected);
}

fn empty_quota(
    snapshot: &tau_proto::HarnessProviderQuotaChanged,
) -> tau_proto::HarnessProviderQuotaChanged {
    tau_proto::HarnessProviderQuotaChanged {
        windows: Vec::new(),
        route_bindings: Vec::new(),
        ..snapshot.clone()
    }
}

/// A configured Provider's report commits before downstream validation and the
/// separate harness-sourced canonical current-state snapshot.
#[test]
fn provider_quota_report_commits_before_canonical_snapshot() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    let debug_path = harness
        .enable_debug_log(&temp.path().join("debug"))
        .expect("enable debug log");
    connect_ready_configured_extension(
        &mut harness,
        "quota-provider",
        "quota-provider",
        tau_proto::ClientKind::Provider,
    );
    harness.set_provider_models(
        &crate::test_connection_id("quota-provider"),
        vec![quota_model()],
    );

    harness
        .handle_extension_event_inner_with_persist(
            &crate::test_connection_id("quota-provider"),
            quota_replace_report("epoch-commit-order", 1_000),
            Some(false),
        )
        .expect("submit quota report");

    let events = committed_quota_events(&harness);
    assert!(matches!(
        events.as_slice(),
        [
            (Some(report_source), Event::ProviderQuotaReplaceReported(_)),
            (
                Some(canonical_source),
                Event::HarnessProviderQuotaChanged(_)
            )
        ] if report_source.as_str() == "quota-provider"
            && canonical_source.as_str() == HARNESS_CONNECTION_ID
    ));
    assert_eq!(
        harness.provider_runtime.quota[&tau_proto::ProviderName::new("chatgpt")]
            .snapshot
            .windows[0]
            .used_basis_points,
        1_000
    );
    let debug_lines = std::fs::read_to_string(debug_path).expect("read debug log");
    let quota_debug = debug_lines
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("debug JSON"))
        .filter(|line| {
            matches!(
                line["event_name"].as_str(),
                Some("provider.quota_replace_reported" | "harness.provider_quota_changed")
            )
        })
        .map(|line| {
            (
                line["source"].as_str().map(str::to_owned),
                line["event_name"]
                    .as_str()
                    .expect("quota debug event name")
                    .to_owned(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        quota_debug,
        [
            (
                Some("quota-provider".to_owned()),
                "provider.quota_replace_reported".to_owned(),
            ),
            (
                Some(HARNESS_CONNECTION_ID.to_owned()),
                "harness.provider_quota_changed".to_owned(),
            ),
        ]
    );
}

/// Self information reads only the prompt model's provider snapshot and marks
/// exact model-to-pool applicability without treating another provider as
/// available.
#[test]
fn self_info_quota_snapshot_is_provider_and_model_scoped() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "quota-provider",
        "quota-provider",
        tau_proto::ClientKind::Provider,
    );
    harness.set_provider_models(
        &crate::test_connection_id("quota-provider"),
        vec![quota_model()],
    );
    let mut window = quota_window(1_234);
    window.usage_observed_at_unix_ms = tau_proto::UnixMillis::new(123_000);
    window.remaining_seconds_at_timing_anchor = None;
    window.timing_anchor_observed_at_unix_ms = None;
    let mut binding = quota_binding();
    binding.observed_at_unix_ms = tau_proto::UnixMillis::new(122_000);
    harness
        .handle_extension_event_inner_with_persist(
            &crate::test_connection_id("quota-provider"),
            Event::ProviderQuotaReplaceReported(tau_proto::ProviderQuotaReplace {
                provider: tau_proto::ProviderName::new("chatgpt"),
                profile_epoch: tau_proto::ProviderQuotaEpoch::parse("epoch-self-info")
                    .expect("epoch"),
                sequence: tau_proto::ProviderQuotaSequence::new(1),
                establishes_new_epoch: true,
                windows: vec![window],
                route_bindings: vec![binding],
            }),
            Some(false),
        )
        .expect("submit quota report");

    let snapshot = harness
        .self_provider_quota_info(&"chatgpt/gpt-5.6-sol".into())
        .expect("current provider quota");
    let binding_age = snapshot
        .model_binding_age_seconds
        .expect("binding observation age");
    assert_eq!(
        snapshot.model_limit_ids,
        vec![tau_proto::ProviderQuotaLimitId::parse("codex").expect("pool")]
    );
    assert_eq!(snapshot.windows.len(), 1);
    assert_eq!(snapshot.windows[0].used_basis_points, 1_234);
    assert!(snapshot.windows[0].applies_to_model);
    let usage_age = snapshot.windows[0]
        .observed_age_seconds
        .expect("usage observation age");
    assert_eq!(binding_age, usage_age + 1);
    assert_eq!(snapshot.windows[0].remaining_seconds, None);
    assert!(
        harness
            .self_provider_quota_info(&"other/model".into())
            .is_none()
    );
    harness
        .handle_extension_event_inner_with_persist(
            &crate::test_connection_id("quota-provider"),
            Event::ProviderQuotaClearReported(tau_proto::ProviderQuotaClear {
                provider: tau_proto::ProviderName::new("chatgpt"),
                profile_epoch: tau_proto::ProviderQuotaEpoch::parse("epoch-self-info")
                    .expect("epoch"),
                sequence: tau_proto::ProviderQuotaSequence::new(2),
            }),
            Some(false),
        )
        .expect("clear quota state");
    let cleared = harness
        .self_provider_quota_info(&"chatgpt/gpt-5.6-sol".into())
        .expect("retained quota capability");
    assert!(cleared.windows.is_empty());
    assert!(cleared.model_limit_ids.is_empty());
    harness.shutdown().expect("shutdown");
}

/// Replace, patch, and clear all traverse generic report commit before their
/// respective downstream canonical current-state transitions.
#[test]
fn provider_quota_report_family_drives_state_end_to_end() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "quota-provider",
        "quota-provider",
        tau_proto::ClientKind::Provider,
    );
    harness.set_provider_models(
        &crate::test_connection_id("quota-provider"),
        vec![quota_model()],
    );
    let epoch = tau_proto::ProviderQuotaEpoch::parse("epoch-family").expect("epoch");
    let reports = [
        Event::ProviderQuotaReplaceReported(tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch.clone(),
            sequence: tau_proto::ProviderQuotaSequence::new(1),
            establishes_new_epoch: true,
            windows: vec![quota_window(1_000)],
            route_bindings: vec![quota_binding()],
        }),
        Event::ProviderQuotaPatchReported(tau_proto::ProviderQuotaPatch {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch.clone(),
            sequence: tau_proto::ProviderQuotaSequence::new(2),
            windows: vec![quota_window(2_000)],
            removed_window_keys: Vec::new(),
            route_bindings: vec![quota_binding()],
        }),
        Event::ProviderQuotaClearReported(tau_proto::ProviderQuotaClear {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch,
            sequence: tau_proto::ProviderQuotaSequence::new(3),
        }),
    ];
    for report in reports {
        harness
            .handle_extension_event_inner_with_persist(
                &crate::test_connection_id("quota-provider"),
                report,
                Some(false),
            )
            .expect("submit quota report");
    }

    assert!(harness.provider_runtime.quota.is_empty());
    let events = committed_quota_events(&harness);
    assert_eq!(events.len(), 6);
    for pair in events.as_chunks::<2>().0 {
        assert!(matches!(
            pair,
            [
                (Some(report_source), report),
                (
                    Some(canonical_source),
                    Event::HarnessProviderQuotaChanged(_)
                )
            ] if report_source.as_str() == "quota-provider"
                && canonical_source.as_str() == HARNESS_CONNECTION_ID
                && matches!(
                    report,
                    Event::ProviderQuotaReplaceReported(_)
                        | Event::ProviderQuotaPatchReported(_)
                        | Event::ProviderQuotaClearReported(_)
                )
        ));
    }
}

/// Payload ownership is downstream domain validation: a configured Provider's
/// unowned report remains committed but cannot mutate state or derive a fact.
#[test]
fn provider_quota_unowned_report_commits_without_canonical_state() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "quota-provider",
        "quota-provider",
        tau_proto::ClientKind::Provider,
    );

    harness
        .handle_extension_event_inner_with_persist(
            &crate::test_connection_id("quota-provider"),
            quota_replace_report("epoch-unowned", 1_000),
            Some(true),
        )
        .expect("submit unowned quota report");

    assert!(harness.provider_runtime.quota.is_empty());
    assert!(matches!(
        committed_quota_events(&harness).as_slice(),
        [(Some(source), Event::ProviderQuotaReplaceReported(_))]
            if source.as_str() == "quota-provider"
    ));
}

/// Even a quota `Emit` with `persist=true` remains runtime-only: cold resume
/// restores neither raw reports nor canonical quota current state.
#[test]
fn provider_quota_reports_and_state_do_not_cold_replay() {
    let temp = TempDir::new().expect("temp dir");
    let state = temp.path().join("state");
    let (session_id, agent_id) = {
        let mut harness = quiet_provider_harness(&state).expect("harness");
        let cid = ensure_test_user_agent(&mut harness);
        let agent_id = durable_agent_id_for_conversation(&harness, &cid);
        let session_id = harness.session_runtime.current_session_id.clone();
        connect_ready_configured_extension(
            &mut harness,
            "quota-provider",
            "quota-provider",
            tau_proto::ClientKind::Provider,
        );
        harness.set_provider_models(
            &crate::test_connection_id("quota-provider"),
            vec![quota_model()],
        );
        harness
            .handle_extension_event_inner_with_persist(
                &crate::test_connection_id("quota-provider"),
                quota_replace_report("epoch-no-replay", 1_000),
                Some(true),
            )
            .expect("submit persist=true quota report");
        assert!(!harness.provider_runtime.quota.is_empty());
        harness.shutdown().expect("shutdown harness");
        (session_id, agent_id)
    };

    let store = tau_core::SessionStore::open(tau_config::settings::sessions_dir_of(&state))
        .expect("reopen session store");
    let records = store
        .session_events(session_id.as_str())
        .expect("session journal");
    assert!(records.iter().any(|record| matches!(
        &record.event,
        Event::SessionAgentLoaded(loaded) if loaded.agent_id == agent_id
    )));
    assert!(
        !records.iter().any(|record| is_quota_event(&record.event)),
        "the durable session journal must contain neither quota reports nor snapshots"
    );
    drop(store);
    let resumed =
        quiet_provider_harness_with_start_reason(&state, tau_proto::SessionStartReason::Resume)
            .expect("resume harness");
    assert!(resumed.provider_runtime.quota.is_empty());
    assert!(!event_log_events(&resumed).iter().any(is_quota_event));
}

/// Quota report names are default-deny authority: configured wrong-kind,
/// unconfigured kind-claiming, UI, and external socket peers cannot commit.
#[test]
fn provider_quota_report_rejects_non_provider_authority() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    for (source, kind) in [
        ("tool-peer", tau_proto::ClientKind::Tool),
        ("core-peer", tau_proto::ClientKind::Core),
        ("action-peer", tau_proto::ClientKind::Action),
    ] {
        connect_ready_configured_extension(&mut harness, source, source, kind);
        harness
            .handle_extension_event_inner_with_persist(
                &crate::test_connection_id(source),
                quota_replace_report("epoch-forbidden", 1_000),
                Some(false),
            )
            .expect("reject configured wrong-kind quota report");
    }
    connect_test_client(
        &mut harness,
        "unconfigured-provider",
        tau_proto::ClientKind::Provider,
    );
    harness
        .handle_extension_event_inner_with_persist(
            &crate::test_connection_id("unconfigured-provider"),
            quota_replace_report("epoch-forbidden", 1_000),
            Some(false),
        )
        .expect("reject unconfigured provider claim");
    for (source, kind) in [
        ("ui-peer", tau_proto::ClientKind::Ui),
        ("external-peer", tau_proto::ClientKind::External),
    ] {
        connect_test_client(&mut harness, source, kind);
        harness
            .handle_client_event_inner_with_persist(
                &crate::test_connection_id(source),
                quota_replace_report("epoch-forbidden", 1_000),
                Some(false),
            )
            .expect("reject client-path quota report");
    }

    assert!(committed_quota_events(&harness).is_empty());
    assert!(harness.provider_runtime.quota.is_empty());
}

/// Exact interception may replace a mutable report; only the committed
/// replacement drives downstream quota validation and state.
#[test]
fn provider_quota_report_replacement_drives_canonical_state() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "quota-provider",
        "quota-provider",
        tau_proto::ClientKind::Provider,
    );
    harness.set_provider_models(
        &crate::test_connection_id("quota-provider"),
        vec![quota_model()],
    );
    connect_test_tool(&mut harness, "interceptor");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_QUOTA_REPLACE_REPORTED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register interceptor");

    harness
        .handle_extension_event_inner_with_persist(
            &crate::test_connection_id("quota-provider"),
            quota_replace_report("epoch-replaced", 1_000),
            Some(false),
        )
        .expect("submit quota report");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(Some(Box::new(quota_replace_report(
                    "epoch-replaced",
                    4_000,
                )))),
            })),
        )
        .expect("replace quota report");

    assert_eq!(
        harness.provider_runtime.quota[&tau_proto::ProviderName::new("chatgpt")]
            .snapshot
            .windows[0]
            .used_basis_points,
        4_000
    );

    harness
        .handle_extension_event_inner_with_persist(
            &crate::test_connection_id("quota-provider"),
            quota_replace_report("epoch-invalid-replacement", 5_000),
            Some(false),
        )
        .expect("submit second quota report");
    let mut invalid_replacement = quota_replace_report("epoch-invalid-replacement", 6_000);
    let Event::ProviderQuotaReplaceReported(replace) = &mut invalid_replacement else {
        unreachable!("quota helper returns replacement report");
    };
    replace.provider = tau_proto::ProviderName::new("unowned");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(Some(Box::new(invalid_replacement))),
            })),
        )
        .expect("replace with invalid quota report");

    assert_eq!(
        harness.provider_runtime.quota[&tau_proto::ProviderName::new("chatgpt")]
            .snapshot
            .windows[0]
            .used_basis_points,
        4_000,
        "the committed replacement must be revalidated downstream"
    );
    assert_eq!(
        committed_quota_events(&harness)
            .iter()
            .filter(|(_, event)| matches!(event, Event::HarnessProviderQuotaChanged(_)))
            .count(),
        1
    );
}

/// Dropping an intercepted quota report prevents both its commit and every
/// downstream current-state effect.
#[test]
fn dropping_provider_quota_report_prevents_canonical_state() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "quota-provider",
        "quota-provider",
        tau_proto::ClientKind::Provider,
    );
    harness.set_provider_models(
        &crate::test_connection_id("quota-provider"),
        vec![quota_model()],
    );
    connect_test_tool(&mut harness, "interceptor");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_QUOTA_REPLACE_REPORTED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register interceptor");

    harness
        .handle_extension_event_inner_with_persist(
            &crate::test_connection_id("quota-provider"),
            quota_replace_report("epoch-dropped", 1_000),
            Some(false),
        )
        .expect("submit quota report");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Drop,
            })),
        )
        .expect("drop quota report");

    assert!(committed_quota_events(&harness).is_empty());
    assert!(harness.provider_runtime.quota.is_empty());
}

/// A report parked before same-source provider replacement still commits with
/// its captured source, but captured-generation revalidation blocks mutation.
#[test]
fn parked_stale_provider_quota_report_cannot_mutate_state() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "quota-provider",
        "quota-provider",
        tau_proto::ClientKind::Provider,
    );
    harness.set_provider_models(
        &crate::test_connection_id("quota-provider"),
        vec![quota_model()],
    );
    connect_test_tool(&mut harness, "interceptor");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::PROVIDER_QUOTA_REPLACE_REPORTED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register interceptor");
    harness
        .handle_extension_event_inner_with_persist(
            &crate::test_connection_id("quota-provider"),
            quota_replace_report("epoch-stale", 1_000),
            Some(false),
        )
        .expect("submit quota report");

    harness.handle_disconnect(&crate::test_connection_id("quota-provider"));
    connect_ready_configured_extension(
        &mut harness,
        "quota-provider",
        "quota-provider",
        tau_proto::ClientKind::Provider,
    );
    harness
        .extensions
        .entries
        .get_mut("quota-provider")
        .expect("replacement provider")
        .instance_id = 43.into();
    harness.set_provider_models(
        &crate::test_connection_id("quota-provider"),
        vec![quota_model()],
    );
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("pass stale report");

    assert!(harness.provider_runtime.quota.is_empty());
    assert!(matches!(
        committed_quota_events(&harness).as_slice(),
        [(Some(source), Event::ProviderQuotaReplaceReported(_))]
            if source.as_str() == "quota-provider"
    ));
}

#[derive(Clone, Copy)]
enum QuotaReportPark {
    OnDepartingProvider,
    BehindOtherEvent,
    OnSurvivingInterceptor,
    OnSocketWatcher,
}

/// A socket watcher can disconnect during delivery of the provider's
/// withdrawal, while still owing a reply to an independent intercept.
struct FailingSocketWatcher;

impl ConnectionSink for FailingSocketWatcher {
    fn send(&mut self, routed: RoutedFrame) -> Result<(), ConnectionSendError> {
        use tau_proto::socket::{Change, Notice};

        if matches!(
            routed.frame,
            HarnessOutputMessage::Socket(delivery)
                if matches!(delivery.notice, Notice::Discovery(Change::Withdrawn(_)))
        ) {
            return Err(ConnectionSendError::new("test socket watcher closed"));
        }
        Ok(())
    }
}

fn connect_failing_quota_socket_watcher(harness: &mut Harness) {
    use tau_proto::socket::{Op, Request};

    harness.runtime_io.bus.connect(Connection::new(
        PendingConnectionMetadata {
            id: Some(crate::test_connection_id("interceptor")),
            name: crate::test_extension_name("interceptor"),
            kind: tau_proto::ClientKind::Tool,
            origin: ConnectionOrigin::InMemory,
        },
        Box::new(FailingSocketWatcher),
    ));
    mark_connected_test_extension_configured(
        harness,
        "interceptor",
        "interceptor",
        tau_proto::ClientKind::Tool,
    );
    for (name, op) in [
        (
            "z",
            Op::Listen {
                name: "quota-test".into(),
                descriptor: Vec::new(),
            },
        ),
        (
            "interceptor",
            Op::Watch {
                publisher: crate::test_extension_name("z"),
                name: "quota-test".into(),
            },
        ),
    ] {
        harness
            .handle_extension_message(
                &crate::test_connection_id(name),
                HarnessInputMessage::Socket(Box::new(Request { endpoint: 1, op })),
            )
            .expect("set up socket watch");
    }
}

fn check_quota_disconnect_handoff(park: QuotaReportPark) {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    for name in ["a", "z"] {
        connect_ready_configured_extension(
            &mut harness,
            name,
            name,
            tau_proto::ClientKind::Provider,
        );
        harness
            .apply_provider_models_snapshot(&crate::test_connection_id(name), vec![quota_model()]);
    }
    let departing = crate::test_connection_id("z");
    let survivor = crate::test_connection_id("a");
    let provider = tau_proto::ProviderName::new("chatgpt");
    harness
        .handle_extension_event_inner_with_persist(
            &departing,
            quota_replace_report("departing-epoch", 1_000),
            Some(false),
        )
        .expect("establish departing quota");
    let initial = harness.provider_runtime.quota[&provider].snapshot.clone();
    assert_eq!(
        harness.provider_runtime.quota[&provider].source_id,
        departing
    );
    let live = subscribe_to_quota(&mut harness, "live-quota-ui");
    assert_eq!(delivered_quota(&live), vec![initial.clone()]);
    let before = committed_quota_events(&harness).len();

    let (interceptor, selector) = match park {
        QuotaReportPark::OnDepartingProvider => {
            ("z", tau_proto::EventName::PROVIDER_QUOTA_REPLACE_REPORTED)
        }
        QuotaReportPark::BehindOtherEvent => ("z", tau_proto::EventName::HARNESS_MODELS_AVAILABLE),
        QuotaReportPark::OnSurvivingInterceptor => {
            connect_test_tool(&mut harness, "interceptor");
            (
                "interceptor",
                tau_proto::EventName::PROVIDER_QUOTA_REPLACE_REPORTED,
            )
        }
        QuotaReportPark::OnSocketWatcher => {
            connect_failing_quota_socket_watcher(&mut harness);
            (
                "interceptor",
                tau_proto::EventName::PROVIDER_QUOTA_REPLACE_REPORTED,
            )
        }
    };
    harness
        .handle_extension_event(
            interceptor,
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(selector.clone())],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register interceptor");
    if matches!(park, QuotaReportPark::BehindOtherEvent) {
        harness.refresh_provider_models_and_publish_state();
    }
    harness
        .handle_extension_event_inner_with_persist(
            &survivor,
            quota_replace_report("surviving-epoch", 2_000),
            Some(false),
        )
        .expect("submit surviving provider's replacement");
    let pending = harness
        .runtime_io
        .publication
        .pending_intercept
        .as_ref()
        .expect("parked intercept");
    assert_eq!(pending.conn_id, crate::test_connection_id(interceptor));
    assert_eq!(pending.event.name(), selector);
    assert_eq!(committed_quota_events(&harness).len(), before);

    harness.handle_disconnect(&departing);
    if matches!(park, QuotaReportPark::OnSocketWatcher) {
        assert!(
            harness
                .runtime_io
                .bus
                .connection(&crate::test_connection_id(interceptor))
                .is_none(),
            "withdrawal delivery must trigger nested interceptor cleanup"
        );
    }
    if matches!(park, QuotaReportPark::OnSurvivingInterceptor) {
        assert_eq!(committed_quota_events(&harness).len(), before);
        harness
            .handle_extension_event(
                interceptor,
                TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                    action: InterceptAction::Pass(None),
                })),
            )
            .expect("pass survivor report after disconnect");
    }

    let accepted = &harness.provider_runtime.quota[&provider];
    assert_eq!(accepted.source_id, survivor);
    assert_eq!(accepted.snapshot.profile_epoch.as_str(), "surviving-epoch");
    assert_eq!(accepted.snapshot.windows, vec![quota_window(2_000)]);
    assert_eq!(accepted.snapshot.route_bindings, vec![quota_binding()]);
    let accepted = accepted.snapshot.clone();
    let cleared = empty_quota(&initial);
    assert_committed_quota_delta(&harness, before, &[cleared.clone(), accepted.clone()]);
    assert_eq!(
        delivered_quota(&live),
        vec![initial, cleared, accepted.clone()]
    );
    let late = subscribe_to_quota(&mut harness, "late-quota-ui");
    assert_eq!(delivered_quota(&late), vec![accepted]);
}

#[test]
fn quota_disconnect_handoff_resumes_report_parked_on_departing_provider() {
    check_quota_disconnect_handoff(QuotaReportPark::OnDepartingProvider);
}

#[test]
fn quota_disconnect_handoff_drains_report_queued_behind_departing_interceptor() {
    check_quota_disconnect_handoff(QuotaReportPark::BehindOtherEvent);
}

#[test]
fn quota_disconnect_handoff_orders_deferred_clear_before_surviving_interceptor_report() {
    check_quota_disconnect_handoff(QuotaReportPark::OnSurvivingInterceptor);
}

#[test]
fn quota_disconnect_handoff_retires_owner_before_socket_delivery_failure_resumes_report() {
    check_quota_disconnect_handoff(QuotaReportPark::OnSocketWatcher);
}

/// Replace/Patch enforce source ownership and strict upstream sequencing while
/// applying complete records by stable key.
#[test]
fn provider_quota_replace_patch_and_spoofing_are_validated() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    let (writer, hints) = ProviderUsageWriter::test_channel();
    harness.provider_runtime.usage_writer = Some(writer);
    harness.set_provider_models(&crate::test_connection_id("owner"), vec![quota_model()]);
    let epoch = tau_proto::ProviderQuotaEpoch::parse("epoch-1").expect("epoch");
    harness.handle_provider_quota_replace(
        &crate::test_connection_id("spoof"),
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch.clone(),
            sequence: tau_proto::ProviderQuotaSequence::new(1),
            establishes_new_epoch: true,
            windows: vec![quota_window(1_000)],
            route_bindings: vec![quota_binding()],
        },
    );
    assert!(harness.provider_runtime.quota.is_empty());
    assert!(
        hints.try_recv().is_err(),
        "unowned reports cannot persist hints"
    );
    harness.handle_provider_quota_replace(
        &crate::test_connection_id("owner"),
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch.clone(),
            sequence: tau_proto::ProviderQuotaSequence::new(1),
            establishes_new_epoch: true,
            windows: vec![quota_window(1_000)],
            route_bindings: vec![quota_binding()],
        },
    );
    assert_eq!(
        harness.provider_runtime.quota[&tau_proto::ProviderName::new("chatgpt")]
            .snapshot
            .sequence,
        tau_proto::ProviderQuotaSequence::new(1)
    );
    assert_eq!(
        hints
            .try_recv()
            .expect("accepted replacement hint")
            .remaining(123_000),
        Some(9000)
    );
    harness.handle_provider_quota_patch(
        &crate::test_connection_id("owner"),
        tau_proto::ProviderQuotaPatch {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch,
            sequence: tau_proto::ProviderQuotaSequence::new(2),
            windows: vec![quota_window(2_000)],
            removed_window_keys: Vec::new(),
            route_bindings: Vec::new(),
        },
    );
    let snapshot =
        &harness.provider_runtime.quota[&tau_proto::ProviderName::new("chatgpt")].snapshot;
    assert_eq!(snapshot.sequence, tau_proto::ProviderQuotaSequence::new(2));
    assert_eq!(snapshot.windows[0].used_basis_points, 2_000);
    assert_eq!(
        hints
            .try_recv()
            .expect("accepted patch hint")
            .remaining(123_000),
        Some(8000)
    );
    let stale = tau_proto::ProviderQuotaPatch {
        provider: tau_proto::ProviderName::new("chatgpt"),
        profile_epoch: snapshot.profile_epoch.clone(),
        sequence: tau_proto::ProviderQuotaSequence::new(2),
        windows: vec![quota_window(0)],
        removed_window_keys: Vec::new(),
        route_bindings: Vec::new(),
    };
    harness.handle_provider_quota_patch(&crate::test_connection_id("owner"), stale);
    assert!(
        hints.try_recv().is_err(),
        "stale sequence cannot persist hints"
    );
    harness.remove_provider_quota(&tau_proto::ProviderName::new("chatgpt"));
    assert!(
        hints.try_recv().is_err(),
        "teardown must retain saved hints"
    );
}

/// A full two-pool account snapshot followed by the exact-model default-pool
/// turn binding projects both pool facts while preserving only `codex` as the
/// applicable route, matching the provider extension's real event sequence.
#[test]
fn provider_quota_two_pool_default_binding_projects_without_ambiguity() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    let (writer, hints) = ProviderUsageWriter::test_channel();
    harness.provider_runtime.usage_writer = Some(writer);
    harness.set_provider_models(&crate::test_connection_id("owner"), vec![quota_model()]);
    let epoch = tau_proto::ProviderQuotaEpoch::parse("epoch-1").expect("epoch");
    harness.handle_provider_quota_replace(
        &crate::test_connection_id("owner"),
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch.clone(),
            sequence: tau_proto::ProviderQuotaSequence::new(1),
            establishes_new_epoch: true,
            windows: vec![
                quota_window_for("codex", 4_400),
                quota_window_for("codex_bengalfox", 0),
            ],
            route_bindings: Vec::new(),
        },
    );
    harness.handle_provider_quota_patch(
        &crate::test_connection_id("owner"),
        tau_proto::ProviderQuotaPatch {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch,
            sequence: tau_proto::ProviderQuotaSequence::new(2),
            windows: Vec::new(),
            removed_window_keys: Vec::new(),
            route_bindings: vec![quota_binding()],
        },
    );
    assert_eq!(
        hints
            .try_recv()
            .expect("replacement hint")
            .remaining(123_000),
        Some(5600)
    );
    assert_eq!(
        hints
            .try_recv()
            .expect("merged patch hint")
            .remaining(123_000),
        Some(5600),
        "binding-only patch must save the merged account constraints"
    );

    let snapshot =
        &harness.provider_runtime.quota[&tau_proto::ProviderName::new("chatgpt")].snapshot;
    assert_eq!(snapshot.windows.len(), 2);
    assert_eq!(snapshot.route_bindings.len(), 1);
    assert_eq!(snapshot.route_bindings[0].model, quota_binding().model);
    assert_eq!(
        snapshot.route_bindings[0]
            .limit_ids
            .iter()
            .map(tau_proto::ProviderQuotaLimitId::as_str)
            .collect::<Vec<_>>(),
        vec!["codex"]
    );
}

/// When duplicate publishers advertise one model, only the effective
/// deterministic route winner may publish quota for that exact binding.
#[test]
fn duplicate_provider_namespace_cannot_spoof_effective_route() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    harness.set_provider_models(&crate::test_connection_id("a-owner"), vec![quota_model()]);
    harness.set_provider_models(&crate::test_connection_id("z-winner"), vec![quota_model()]);
    let replace = |sequence| tau_proto::ProviderQuotaReplace {
        provider: tau_proto::ProviderName::new("chatgpt"),
        profile_epoch: tau_proto::ProviderQuotaEpoch::parse("epoch-1").expect("epoch"),
        sequence,
        establishes_new_epoch: true,
        windows: vec![quota_window(1_000)],
        route_bindings: vec![quota_binding()],
    };
    harness.handle_provider_quota_replace(
        &crate::test_connection_id("a-owner"),
        replace(tau_proto::ProviderQuotaSequence::new(1)),
    );
    assert!(harness.provider_runtime.quota.is_empty());
    harness.handle_provider_quota_replace(
        &crate::test_connection_id("z-winner"),
        replace(tau_proto::ProviderQuotaSequence::new(1)),
    );
    assert_eq!(
        harness.provider_runtime.quota[&tau_proto::ProviderName::new("chatgpt")]
            .source_id
            .as_str(),
        "z-winner"
    );
}

/// Distinct effective routes split across two sources make the whole account
/// namespace ambiguous and therefore suppress all quota authority.
#[test]
fn split_namespace_ownership_fails_closed() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    let mut second = quota_model();
    second.id = "chatgpt/gpt-other".into();
    harness.set_provider_models(&crate::test_connection_id("owner-a"), vec![quota_model()]);
    harness.set_provider_models(&crate::test_connection_id("owner-b"), vec![second]);
    harness.handle_provider_quota_replace(
        &crate::test_connection_id("owner-a"),
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: tau_proto::ProviderQuotaEpoch::parse("epoch-1").expect("epoch"),
            sequence: tau_proto::ProviderQuotaSequence::new(1),
            establishes_new_epoch: true,
            windows: vec![quota_window(1_000)],
            route_bindings: vec![quota_binding()],
        },
    );
    assert!(harness.provider_runtime.quota.is_empty());
}

/// Harness-local model metadata invalidation does not consume provider sequence
/// space. Newer account reports may still carry invalidated route evidence.
#[test]
fn model_change_preserves_provider_sequence_space() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    harness
        .apply_provider_models_snapshot(&crate::test_connection_id("owner"), vec![quota_model()]);
    let epoch = tau_proto::ProviderQuotaEpoch::parse("epoch-1").expect("epoch");
    harness.handle_provider_quota_replace(
        &crate::test_connection_id("owner"),
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch.clone(),
            sequence: tau_proto::ProviderQuotaSequence::new(1),
            establishes_new_epoch: true,
            windows: vec![quota_window(1_000)],
            route_bindings: vec![quota_binding()],
        },
    );
    let mut changed = quota_model();
    changed.context_window = tau_proto::TokenCount::new(200_000);
    harness.apply_provider_models_snapshot(&crate::test_connection_id("owner"), vec![changed]);
    assert_eq!(
        harness.provider_runtime.quota[&tau_proto::ProviderName::new("chatgpt")]
            .snapshot
            .sequence,
        tau_proto::ProviderQuotaSequence::new(1)
    );
    let provider = tau_proto::ProviderName::new("chatgpt");
    let owner = crate::test_connection_id("owner");
    assert!(
        harness.provider_runtime.quota[&provider]
            .snapshot
            .route_bindings
            .is_empty()
    );
    let mut replacement = tau_proto::ProviderQuotaReplace {
        provider: provider.clone(),
        profile_epoch: epoch.clone(),
        sequence: tau_proto::ProviderQuotaSequence::new(2),
        establishes_new_epoch: false,
        windows: vec![quota_window(2_000)],
        route_bindings: vec![quota_binding()],
    };
    harness.handle_provider_quota_replace(&owner, replacement.clone());
    let snapshot = &harness.provider_runtime.quota[&provider].snapshot;
    assert_eq!(snapshot.sequence, replacement.sequence);
    assert_eq!(snapshot.windows, replacement.windows);
    assert!(snapshot.route_bindings.is_empty());

    let mut expected = Vec::new();
    for (sequence, observed) in [(3, 122_999), (4, 123_001), (5, 123_000)] {
        let binding = tau_proto::ProviderQuotaRouteBinding {
            observed_at_unix_ms: tau_proto::UnixMillis::new(observed),
            ..quota_binding()
        };
        if sequence == 4 {
            expected.push(binding.clone());
        }
        let window = quota_window(u16::try_from(sequence).expect("small test sequence") * 1_000);
        harness.handle_provider_quota_patch(
            &owner,
            tau_proto::ProviderQuotaPatch {
                provider: provider.clone(),
                profile_epoch: epoch.clone(),
                sequence: tau_proto::ProviderQuotaSequence::new(sequence),
                windows: vec![window.clone()],
                removed_window_keys: Vec::new(),
                route_bindings: vec![binding],
            },
        );
        let snapshot = &harness.provider_runtime.quota[&provider].snapshot;
        assert_eq!(
            snapshot.sequence,
            tau_proto::ProviderQuotaSequence::new(sequence)
        );
        assert_eq!(snapshot.windows, vec![window]);
        assert_eq!(snapshot.route_bindings, expected);
    }
    harness.apply_provider_models_snapshot(&owner, vec![quota_model()]);
    replacement.profile_epoch = tau_proto::ProviderQuotaEpoch::parse("epoch-2").expect("epoch");
    replacement.establishes_new_epoch = true;
    harness.handle_provider_quota_replace(&owner, replacement);
    assert_eq!(
        harness.provider_runtime.quota[&provider]
            .snapshot
            .route_bindings,
        vec![quota_binding()]
    );
}

/// A sparse quota patch cannot restore a binding for a withdrawn route, and
/// rejecting it preserves both the canonical snapshot and provider sequence.
#[test]
fn withdrawn_route_binding_patch_is_observable_but_rejected() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "owner",
        "owner",
        tau_proto::ClientKind::Provider,
    );
    let owner = crate::test_connection_id("owner");
    let model = quota_model();
    let mut retained_model = quota_model();
    retained_model.id = "chatgpt/gpt-5.7-sol".into();
    let retained_binding = tau_proto::ProviderQuotaRouteBinding {
        model: retained_model.id.clone(),
        ..quota_binding()
    };
    harness.apply_provider_models_snapshot(&owner, vec![model.clone(), retained_model.clone()]);
    let epoch = tau_proto::ProviderQuotaEpoch::parse("epoch-withdrawn-route").expect("epoch");
    harness.handle_provider_quota_replace(
        &owner,
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch.clone(),
            sequence: tau_proto::ProviderQuotaSequence::new(1),
            establishes_new_epoch: true,
            windows: vec![quota_window(1_000)],
            route_bindings: vec![quota_binding(), retained_binding.clone()],
        },
    );

    let before = committed_quota_events(&harness).len();
    harness.apply_provider_models_snapshot(&owner, vec![retained_model.clone()]);
    let provider = tau_proto::ProviderName::new("chatgpt");
    let withdrawn_snapshot = harness.provider_runtime.quota[&provider].snapshot.clone();
    assert_eq!(
        withdrawn_snapshot.sequence,
        tau_proto::ProviderQuotaSequence::new(1)
    );
    assert_eq!(withdrawn_snapshot.windows, vec![quota_window(1_000)]);
    assert_eq!(withdrawn_snapshot.route_bindings, vec![retained_binding]);
    assert_committed_quota_delta(&harness, before, std::slice::from_ref(&withdrawn_snapshot));
    let canonical_count = committed_quota_events(&harness)
        .iter()
        .filter(|(_, event)| matches!(event, Event::HarnessProviderQuotaChanged(_)))
        .count();

    let invalid_patch = tau_proto::ProviderQuotaPatch {
        provider: provider.clone(),
        profile_epoch: epoch.clone(),
        sequence: tau_proto::ProviderQuotaSequence::new(2),
        windows: Vec::new(),
        removed_window_keys: Vec::new(),
        route_bindings: vec![quota_binding()],
    };
    harness
        .handle_extension_event_inner_with_persist(
            &owner,
            Event::ProviderQuotaPatchReported(invalid_patch.clone()),
            Some(false),
        )
        .expect("submit withdrawn-route quota patch");

    assert_eq!(
        harness.provider_runtime.quota[&provider].snapshot, withdrawn_snapshot,
        "rejected patch must not mutate canonical state or consume its sequence"
    );
    let committed = committed_quota_events(&harness);
    assert!(matches!(
        committed.last(),
        Some((Some(source), Event::ProviderQuotaPatchReported(patch)))
            if source == &owner && patch == &invalid_patch
    ));
    assert_eq!(
        committed
            .iter()
            .filter(|(_, event)| matches!(event, Event::HarnessProviderQuotaChanged(_)))
            .count(),
        canonical_count,
        "the raw report remains observable without a canonical successor"
    );

    harness.apply_provider_models_snapshot(&owner, vec![model, retained_model]);
    assert_eq!(
        harness.provider_runtime.quota[&provider]
            .snapshot
            .route_bindings,
        withdrawn_snapshot.route_bindings,
        "route reintroduction must not revive the rejected binding"
    );
    let late_events = connect_test_client(&mut harness, "late-quota-ui", tau_proto::ClientKind::Ui);
    let selectors = vec![EventSelector::Exact(
        tau_proto::EventName::HARNESS_PROVIDER_QUOTA_CHANGED,
    )];
    harness
        .complete_subscription(
            &crate::test_connection_id("late-quota-ui"),
            selectors.clone(),
            selectors,
        )
        .expect("subscribe after route reintroduction");
    let late_snapshot = late_events
        .lock()
        .expect("events")
        .iter()
        .find_map(|routed| match &routed.frame {
            HarnessOutputMessage::Deliver(delivery) => match delivery.event.as_ref() {
                Event::HarnessProviderQuotaChanged(changed) => Some(changed.clone()),
                _ => None,
            },
            _ => None,
        })
        .expect("canonical quota catch-up");
    assert_eq!(late_snapshot, withdrawn_snapshot);

    let mut fresh_patch = invalid_patch;
    fresh_patch.route_bindings[0].observed_at_unix_ms = tau_proto::UnixMillis::new(123_001);
    let fresh = fresh_patch.route_bindings[0].clone();
    harness.handle_provider_quota_patch(&owner, fresh_patch);
    let accepted = &harness.provider_runtime.quota[&provider].snapshot;
    assert_eq!(
        accepted.sequence,
        tau_proto::ProviderQuotaSequence::new(2),
        "the rejected sequence remains reusable once its exact route exists"
    );
    assert_eq!(accepted.route_bindings.len(), 2);
    assert!(accepted.route_bindings.contains(&fresh));
    assert!(
        accepted
            .route_bindings
            .contains(&withdrawn_snapshot.route_bindings[0])
    );
}

/// Splitting a provider across two connections invalidates the whole snapshot,
/// including bindings for routes that did not themselves change.
#[test]
fn quota_split_ownership_publishes_only_empty_current_state() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    for name in ["a", "z"] {
        connect_ready_configured_extension(
            &mut harness,
            name,
            name,
            tau_proto::ClientKind::Provider,
        );
    }
    let a = crate::test_connection_id("a");
    let z = crate::test_connection_id("z");
    let mut second_model = quota_model();
    second_model.id = "chatgpt/gpt-5.7-sol".into();
    let second_binding = tau_proto::ProviderQuotaRouteBinding {
        model: second_model.id.clone(),
        ..quota_binding()
    };
    harness.apply_provider_models_snapshot(&a, vec![quota_model()]);
    harness.apply_provider_models_snapshot(&z, vec![quota_model(), second_model.clone()]);
    let Event::ProviderQuotaReplaceReported(mut report) =
        quota_replace_report("split-epoch", 1_000)
    else {
        unreachable!();
    };
    report.route_bindings.push(second_binding.clone());
    let provider = report.provider.clone();
    harness
        .handle_extension_event_inner_with_persist(
            &z,
            Event::ProviderQuotaReplaceReported(report),
            Some(false),
        )
        .expect("establish quota for both routes");
    let initial = harness.provider_runtime.quota[&provider].snapshot.clone();
    assert_eq!(
        initial.route_bindings,
        vec![quota_binding(), second_binding]
    );
    let before = committed_quota_events(&harness).len();

    harness.apply_provider_models_snapshot(&z, vec![second_model.clone()]);

    assert_eq!(harness.provider_runtime.model_routes[&quota_model().id], a);
    assert_eq!(harness.provider_runtime.model_routes[&second_model.id], z);
    assert!(!harness.provider_runtime.quota.contains_key(&provider));
    let cleared = empty_quota(&initial);
    assert_committed_quota_delta(&harness, before, std::slice::from_ref(&cleared));
    let late = subscribe_to_quota(&mut harness, "late-quota-ui");
    assert_eq!(delivered_quota(&late), vec![cleared]);
}

/// Withdrawing the last effective model clears sensitive account state while
/// retaining an empty running-harness capability for late subscribers; a later
/// accepted replacement restores current state and supersedes that capability.
#[test]
fn quota_catch_up_preserves_clocks_and_model_withdrawal_clears() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    let owner = crate::test_connection_id("owner");
    connect_ready_configured_extension(
        &mut harness,
        "owner",
        "owner",
        tau_proto::ClientKind::Provider,
    );
    harness.set_provider_models(&owner, vec![quota_model()]);
    let report = quota_replace_report("epoch-1", 1_000);
    harness
        .handle_extension_event_inner_with_persist(&owner, report.clone(), Some(false))
        .expect("submit quota report");
    assert!(committed_quota_events(&harness).contains(&(Some(owner.clone()), report)));
    let events = connect_test_client(&mut harness, "late-quota-ui", tau_proto::ClientKind::Ui);
    let historical_selectors = [
        tau_proto::EventName::HARNESS_PROVIDER_QUOTA_CHANGED,
        tau_proto::EventName::PROVIDER_QUOTA_REPLACE_REPORTED,
        tau_proto::EventName::PROVIDER_QUOTA_PATCH_REPORTED,
        tau_proto::EventName::PROVIDER_QUOTA_CLEAR_REPORTED,
    ]
    .into_iter()
    .map(EventSelector::Exact)
    .collect();
    harness
        .complete_subscription(
            &crate::test_connection_id("late-quota-ui"),
            historical_selectors,
            vec![EventSelector::Exact(
                tau_proto::EventName::HARNESS_PROVIDER_QUOTA_CHANGED,
            )],
        )
        .expect("subscribe to quota current state");
    let routed_events = events.lock().expect("events");
    let observed: Vec<_> = routed_events
        .iter()
        .filter_map(|routed| match &routed.frame {
            HarnessOutputMessage::Deliver(delivery) if is_quota_event(&delivery.event) => {
                Some((&routed.source_id, delivery.event.as_ref()))
            }
            _ => None,
        })
        .collect();
    let [(Some(source), Event::HarnessProviderQuotaChanged(snapshot))] = observed.as_slice() else {
        panic!("expected only one canonical quota snapshot, got {observed:?}");
    };
    assert_eq!(source.as_str(), HARNESS_CONNECTION_ID);
    assert_eq!(snapshot.windows, vec![quota_window(1_000)]);
    assert_eq!(snapshot.route_bindings, vec![quota_binding()]);
    drop(routed_events);
    let provider = tau_proto::ProviderName::new("chatgpt");
    let expected_clear = empty_quota(&harness.provider_runtime.quota[&provider].snapshot);
    let before = committed_quota_events(&harness).len();
    harness.apply_provider_models_snapshot(&owner, Vec::new());
    assert!(harness.provider_runtime.quota.is_empty());
    assert_committed_quota_delta(&harness, before, std::slice::from_ref(&expected_clear));
    let cleared_events = subscribe_to_quota(&mut harness, "post-clear-quota-ui");
    assert_eq!(
        delivered_quota(&cleared_events),
        vec![expected_clear],
        "late subscribers must retain the same running-harness capability as live clients"
    );
    harness.apply_provider_models_snapshot(&owner, vec![quota_model()]);
    harness.handle_provider_quota_replace(
        &owner,
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: tau_proto::ProviderQuotaEpoch::parse("epoch-1").expect("epoch"),
            sequence: tau_proto::ProviderQuotaSequence::new(2),
            establishes_new_epoch: false,
            windows: vec![quota_window(2_000)],
            route_bindings: vec![quota_binding()],
        },
    );
    assert_eq!(
        harness.provider_runtime.quota[&tau_proto::ProviderName::new("chatgpt")]
            .snapshot
            .sequence,
        tau_proto::ProviderQuotaSequence::new(2)
    );
    assert!(
        harness.provider_runtime.quota[&provider]
            .snapshot
            .route_bindings
            .is_empty()
    );
    assert!(
        harness.provider_runtime.quota_capabilities.is_empty(),
        "new current state supersedes the cleared capability snapshot"
    );
}

/// Peers cannot author canonical quota state, while actual canonical
/// publication overrides interceptor replacement and Drop.
#[test]
fn validated_quota_projection_is_must_pass_and_immutable() {
    let original = Event::HarnessProviderQuotaChanged(tau_proto::HarnessProviderQuotaChanged {
        provider: tau_proto::ProviderName::new("chatgpt"),
        profile_epoch: tau_proto::ProviderQuotaEpoch::parse("epoch-1").expect("epoch"),
        sequence: tau_proto::ProviderQuotaSequence::new(1),
        windows: vec![quota_window(1_000)],
        route_bindings: vec![quota_binding()],
    });
    let replacement = Event::HarnessProviderQuotaChanged(tau_proto::HarnessProviderQuotaChanged {
        provider: tau_proto::ProviderName::new("chatgpt"),
        profile_epoch: tau_proto::ProviderQuotaEpoch::parse("epoch-1").expect("epoch"),
        sequence: tau_proto::ProviderQuotaSequence::new(1),
        windows: vec![quota_window(9_000)],
        route_bindings: vec![quota_binding()],
    });
    assert!(super::super::interception::event_must_pass_by_default(
        &tau_proto::EventName::HARNESS_PROVIDER_QUOTA_CHANGED
    ));
    assert!(
        super::super::interception::immutable_protected_fact_was_modified(&original, &replacement)
    );
    assert!(Harness::is_peer_forbidden_harness_fact(&original));

    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut harness,
        "quota-provider",
        "quota-provider",
        tau_proto::ClientKind::Provider,
    );
    harness
        .handle_extension_event_inner_with_persist(
            &crate::test_connection_id("quota-provider"),
            original.clone(),
            Some(false),
        )
        .expect("reject peer-authored canonical state");
    assert!(committed_quota_events(&harness).is_empty());

    connect_test_tool(&mut harness, "interceptor");
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::HARNESS_PROVIDER_QUOTA_CHANGED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("register interceptor");

    harness.publish_event(
        Some(&crate::test_connection_id(HARNESS_CONNECTION_ID)),
        original.clone(),
    );
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(Some(Box::new(replacement))),
            })),
        )
        .expect("attempt canonical replacement");
    harness.publish_event(
        Some(&crate::test_connection_id(HARNESS_CONNECTION_ID)),
        original.clone(),
    );
    harness
        .handle_extension_event(
            "interceptor",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Drop,
            })),
        )
        .expect("attempt canonical drop");

    let canonical = committed_quota_events(&harness);
    assert_eq!(canonical.len(), 2);
    assert!(canonical.iter().all(|(source, event)| {
        source.as_deref() == Some(HARNESS_CONNECTION_ID) && event == &original
    }));
}

/// Explicit Clear retires its epoch at the provider's actual sequence and
/// prevents stale same-epoch or previously replaced epochs from resurrecting.
#[test]
fn provider_quota_clear_orders_and_retires_epochs() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    harness.set_provider_models(&crate::test_connection_id("owner"), vec![quota_model()]);
    let epoch_a = tau_proto::ProviderQuotaEpoch::parse("epoch-a").expect("epoch");
    harness.handle_provider_quota_replace(
        &crate::test_connection_id("owner"),
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch_a.clone(),
            sequence: tau_proto::ProviderQuotaSequence::new(5),
            establishes_new_epoch: true,
            windows: vec![quota_window(1_000)],
            route_bindings: vec![quota_binding()],
        },
    );
    harness.handle_provider_quota_clear(
        &crate::test_connection_id("owner"),
        tau_proto::ProviderQuotaClear {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch_a.clone(),
            sequence: tau_proto::ProviderQuotaSequence::new(6),
        },
    );
    assert!(harness.provider_runtime.quota.is_empty());
    assert!(
        harness.provider_runtime.quota_retired_epochs[&tau_proto::ProviderName::new("chatgpt")]
            .contains(&epoch_a)
    );
    harness.handle_provider_quota_replace(
        &crate::test_connection_id("owner"),
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch_a,
            sequence: tau_proto::ProviderQuotaSequence::new(7),
            establishes_new_epoch: true,
            windows: vec![quota_window(2_000)],
            route_bindings: vec![quota_binding()],
        },
    );
    assert!(harness.provider_runtime.quota.is_empty());
    harness.handle_provider_quota_replace(
        &crate::test_connection_id("owner"),
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: tau_proto::ProviderQuotaEpoch::parse("epoch-b").expect("epoch"),
            sequence: tau_proto::ProviderQuotaSequence::new(1),
            establishes_new_epoch: true,
            windows: vec![quota_window(2_000)],
            route_bindings: vec![quota_binding()],
        },
    );
    assert_eq!(
        harness.provider_runtime.quota[&tau_proto::ProviderName::new("chatgpt")]
            .snapshot
            .profile_epoch
            .as_str(),
        "epoch-b"
    );
}

/// A profile rotation while route authority is absent can recover from the
/// restored sole owner with its next authoritative full replacement.
#[test]
fn restored_owner_accepts_unretired_rotated_full_epoch() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    harness
        .apply_provider_models_snapshot(&crate::test_connection_id("owner"), vec![quota_model()]);
    harness.handle_provider_quota_replace(
        &crate::test_connection_id("owner"),
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: tau_proto::ProviderQuotaEpoch::parse("epoch-e").expect("epoch"),
            sequence: tau_proto::ProviderQuotaSequence::new(1),
            establishes_new_epoch: true,
            windows: vec![quota_window(1_000)],
            route_bindings: vec![quota_binding()],
        },
    );
    harness.apply_provider_models_snapshot(&crate::test_connection_id("owner"), Vec::new());
    harness
        .apply_provider_models_snapshot(&crate::test_connection_id("owner"), vec![quota_model()]);
    harness.handle_provider_quota_replace(
        &crate::test_connection_id("owner"),
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: tau_proto::ProviderQuotaEpoch::parse("epoch-f").expect("epoch"),
            sequence: tau_proto::ProviderQuotaSequence::new(2),
            establishes_new_epoch: false,
            windows: vec![quota_window(2_000)],
            route_bindings: vec![quota_binding()],
        },
    );
    assert_eq!(
        harness.provider_runtime.quota[&tau_proto::ProviderName::new("chatgpt")]
            .snapshot
            .profile_epoch
            .as_str(),
        "epoch-f"
    );
}

/// An explicit higher-sequence clear consumes a route-loss tombstone and
/// permanently retires that epoch instead of allowing later recovery.
#[test]
fn clear_consumes_matching_route_loss_tombstone() {
    let temp = TempDir::new().expect("temp dir");
    let mut harness = quiet_provider_harness(temp.path()).expect("harness");
    harness
        .apply_provider_models_snapshot(&crate::test_connection_id("owner"), vec![quota_model()]);
    let epoch = tau_proto::ProviderQuotaEpoch::parse("epoch-e").expect("epoch");
    harness.handle_provider_quota_replace(
        &crate::test_connection_id("owner"),
        tau_proto::ProviderQuotaReplace {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch.clone(),
            sequence: tau_proto::ProviderQuotaSequence::new(1),
            establishes_new_epoch: true,
            windows: vec![quota_window(1_000)],
            route_bindings: vec![quota_binding()],
        },
    );
    harness.apply_provider_models_snapshot(&crate::test_connection_id("owner"), Vec::new());
    assert!(
        harness
            .provider_runtime
            .quota_tombstones
            .contains_key(&tau_proto::ProviderName::new("chatgpt"))
    );
    harness.handle_provider_quota_clear(
        &crate::test_connection_id("owner"),
        tau_proto::ProviderQuotaClear {
            provider: tau_proto::ProviderName::new("chatgpt"),
            profile_epoch: epoch.clone(),
            sequence: tau_proto::ProviderQuotaSequence::new(2),
        },
    );
    assert!(
        !harness
            .provider_runtime
            .quota_tombstones
            .contains_key(&tau_proto::ProviderName::new("chatgpt"))
    );
    assert!(
        harness.provider_runtime.quota_retired_epochs[&tau_proto::ProviderName::new("chatgpt")]
            .contains(&epoch)
    );
}
