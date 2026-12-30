//! Live and cold standalone costs across inactive durable memberships.

use std::collections::BTreeMap;
use std::fs::File;

use tau_proto::SessionStartReason::{Initial, Resume};

use super::*;
use crate::harness::tests::history_reader::reload_runtime_with_incarnation;

fn seed_member(state: &Path, name: &str, active: bool) {
    let mut sessions =
        tau_core::SessionStore::open_fixture(tau_config::settings::sessions_dir_of(state))
            .expect("sessions");
    sessions.record_session_meta("s1").expect("manifest");
    seed_in(&mut sessions, name, active);
}

fn seed_in(sessions: &mut tau_core::SessionStore, name: &str, active: bool) {
    let agent_id = crate::parse_agent_id(name);
    sessions
        .append_session_event(
            "s1",
            None,
            Event::SessionAgentLoaded(tau_proto::SessionAgentLoaded {
                main: false,
                agent_initialization_id: tau_proto::AgentInitializationId::parse(format!(
                    "init-{name}"
                ))
                .expect("initialization ID"),
                session_id: test_session_id("s1"),
                agent_id: agent_id.clone(),
                ephemeral: false,
            }),
        )
        .expect("membership");
    if !active {
        sessions
            .append_session_event(
                "s1",
                None,
                Event::SessionAgentUnloaded(tau_proto::SessionAgentUnloaded {
                    session_id: test_session_id("s1"),
                    agent_id,
                }),
            )
            .expect("historical membership");
    }
}

fn seed_creation(store: &mut tau_core::AgentStore, name: &str, creator: Option<&str>) {
    store
        .append_agent_event(
            name,
            None,
            Event::AgentStarted(tau_proto::AgentStarted {
                creator: Some(creator.map_or(tau_proto::AgentCreator::User, |id| {
                    tau_proto::AgentCreator::Agent {
                        session_id: test_session_id("s1"),
                        agent_id: crate::parse_agent_id(id),
                    }
                })),
                parent_agent: None,
                agent_id: crate::parse_agent_id(name),
                role: "engineer".to_owned(),
                display_name: None,
                metadata: Vec::new(),
                ephemeral: false,
            }),
        )
        .expect("creation");
}

#[test]
fn standalone_live_and_late_costs_cross_unloaded_creator_and_replay_once() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path();
    let mut store = project_agent_fixture(state);
    seed_creation(&mut store, "parent", None);
    seed_creation(&mut store, "middle", Some("parent"));
    seed_creation(&mut store, "main", Some("middle"));
    drop(store);
    seed_member(state, "parent", true);
    seed_member(state, "middle", false);
    seed_member(state, "main", true);

    let mut h = quiet_provider_harness_with_start_reason(state, Resume).expect("cold resume");
    let leaf = crate::parse_agent_id("main");
    let parent = crate::parse_agent_id("parent");
    let middle = crate::parse_agent_id("middle");
    assert!(!h.agent_runtime.agent_registry.agents.contains_key(&middle));
    finish_test_agent_context_wait(&mut h, &leaf);
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("test model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let mut cost = 0;
    for index in 0..2 {
        h.handle_compact_request(
            crate::harness::harness_connection_id(),
            test_session_id("s1"),
            Some(&leaf),
        );
        let prompt = read_nth_prompt_created(&h, index);
        if index == 1 {
            h.handle_cancel_prompt(
                crate::harness::harness_connection_id(),
                &tau_proto::UiCancelPrompt {
                    session_id: test_session_id("s1"),
                    target_agent_id: Some(leaf.clone()),
                    agent_prompt_id: Some(prompt.agent_prompt_id.clone()),
                },
            );
        }
        let mut response = strict_fake_compact_response(&prompt).expect("compact response");
        response.usage = Some(tau_proto::ProviderTokenUsage {
            prompt_sent_tokens: 1000,
            response_received_tokens: 100,
            ..Default::default()
        });
        let before = event_log_events(&h).len();
        h.handle_provider_response_finished(response)
            .expect("handle terminal");
        let events = event_log_events(&h);
        let delta = &events[before..];
        let increment = delta
            .iter()
            .find_map(|event| match event {
                Event::ProviderStandaloneExecutionAccounted(fact) if index == 0 => {
                    fact.estimated_api_cost_increment
                }
                Event::ProviderStandaloneExecutionAccountingCorrected(fact) if index == 1 => {
                    fact.estimated_api_cost_increment
                }
                _ => None,
            })
            .expect("known cost")
            .as_picodollars();
        assert!(increment > 0);
        cost += increment;
        let mut snapshots = BTreeMap::new();
        for event in delta {
            if let Event::AgentStatsUpdated(stats) = event {
                snapshots.insert(
                    stats.agent_id.clone(),
                    (
                        stats.estimated_api_cost.as_picodollars(),
                        stats.creator_subtree_estimated_api_cost.as_picodollars(),
                    ),
                );
            }
        }
        assert_eq!(
            snapshots,
            BTreeMap::from([(leaf.clone(), (cost, cost)), (parent.clone(), (0, cost))])
        );
    }
    let usage = h.session_runtime.current_session_state.token_usage.clone();
    assert_eq!(usage.total.requests, 2);
    assert_eq!(usage.total.sent_tokens, 2000);
    assert_eq!(usage.total.received_tokens, 200);
    h.shutdown().expect("shutdown");
    drop(h);

    for reason in [Resume, Initial] {
        let mut h =
            quiet_provider_harness_with_start_reason(state, reason).expect("restore accounting");
        let check = |h: &Harness| {
            assert_eq!(h.session_runtime.current_session_state.token_usage, usage);
            let ledger = &h.agent_runtime.agent_registry.cost_ledger;
            for id in [&parent, &middle, &leaf] {
                assert_eq!(
                    ledger.self_cost(id).as_picodollars(),
                    if id == &leaf { cost } else { 0 }
                );
                assert_eq!(ledger.creator_subtree_cost(id).as_picodollars(), cost);
            }
        };
        check(&h);
        assert!(h.native_history_complete_for_test());
        reload_runtime_with_incarnation(&mut h, &middle, 999);
        assert!(
            h.agent_runtime
                .agent_registry
                .session_loaded
                .contains(&middle)
        );
        check(&h);
        h.shutdown().expect("shutdown");
    }
}

fn replay_warnings(h: &mut Harness) -> Vec<String> {
    let ui = crate::test_connection_id("late-ui");
    let sink = connect_test_client(h, ui.as_str(), tau_proto::ClientKind::Ui);
    h.handle_client_event(
        &ui,
        TestProtocolItem::Message(subscribe_history_and_live(vec![EventSelector::Prefix(
            "harness.".to_owned(),
        )])),
    )
    .expect("subscribe");
    sink.lock()
        .expect("UI sink")
        .iter()
        .filter_map(|frame| match peel_inner_event(&frame.frame) {
            Some(Event::HarnessNotice(info))
                if info.level == tau_proto::NoticeLevel::Warning
                    && info.purpose == tau_proto::NoticePurpose::Alert =>
            {
                Some(info.message.clone())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn standalone_restore_filters_each_writer_and_replays_one_generic_warning() {
    for denied_creation in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let state = td.path();
        let mut store = project_agent_fixture(state);
        seed_creation(&mut store, "parent", None);
        if denied_creation {
            store.bind_trace_origin(test_session_id("s1"), Path::new("/other-project"));
        }
        seed_creation(&mut store, "main", Some("parent"));
        store.bind_trace_origin(
            test_session_id("s1"),
            &state
                .join("test-project")
                .canonicalize()
                .expect("project root"),
        );
        append_seed_standalone_accounting(&mut store, "s1", "allowed", 101);
        let session = if denied_creation { "s1" } else { "s2" };
        store.bind_trace_origin(test_session_id(session), Path::new("/other-project"));
        append_seed_standalone_accounting(&mut store, session, "denied", 202);
        drop(store);
        seed_member(state, "parent", false);
        seed_member(state, "main", false);
        let mut h =
            quiet_provider_harness_with_start_reason(state, Initial).expect("restore accounting");
        assert!(h.agent_runtime.agent_registry.roster_valid);
        assert!(!h.native_history_complete_for_test());
        assert_eq!(
            h.session_runtime
                .current_session_state
                .token_usage
                .total
                .requests,
            1
        );
        let ledger = &h.agent_runtime.agent_registry.cost_ledger;
        assert_eq!(
            ledger
                .self_cost(&crate::parse_agent_id("main"))
                .as_picodollars(),
            101
        );
        assert_eq!(
            ledger
                .creator_subtree_cost(&crate::parse_agent_id("parent"))
                .as_picodollars(),
            if denied_creation { 0 } else { 101 }
        );
        let mut warnings = replay_warnings(&mut h);
        // The startup hint depends on the ambient Tau config, not on restore.
        warnings.retain(|message| {
            message != "no config found; run `tau init` to create sample config files"
        });
        assert_eq!(
            warnings,
            [
                "Some historical records were excluded by project policy; restored accounting and creator attribution may be incomplete."
            ]
        );
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn standalone_restore_missing_inactive_journal_fails_whole_batch() {
    let td = TempDir::new().expect("tempdir");
    let state = td.path();
    let mut store = project_agent_fixture(state);
    seed_creation(&mut store, "main", None);
    append_seed_standalone_accounting(&mut store, "s1", "good", 101);
    drop(store);
    // Resume stages a leased journal before the inactive snapshot fails.
    seed_member(state, "main", true);
    seed_member(state, "missing", false);
    for reason in [Initial, Resume] {
        let mut h =
            quiet_provider_harness_with_start_reason(state, reason).expect("restore accounting");
        assert!(!h.agent_runtime.agent_registry.roster_valid);
        assert!(!h.native_history_complete_for_test());
        assert_eq!(
            h.session_runtime
                .current_session_state
                .token_usage
                .total
                .requests,
            0
        );
        let error = h
            .prepare_serve_main()
            .expect_err("fatal restoration")
            .to_string();
        assert!(
            error.contains("failed to restore standalone accounting for `missing`")
                && error.contains("agent journal not found"),
            "{error}"
        );
        assert!(
            h.session_runtime
                .current_session_state
                .main_candidate
                .is_none()
        );
        if reason == Initial {
            let warnings = replay_warnings(&mut h);
            assert!(
                warnings.iter().any(|message| message
                    .contains("standalone accounting for `missing`")
                    && message.contains("/missing")),
                "{warnings:?}"
            );
        }
        h.shutdown().expect("shutdown");
    }
}

#[test]
fn standalone_restore_bounds_inactive_descriptors() {
    let output = path_std_process_Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--ignored",
            "--exact",
            "harness::tests::dispatch::compaction::standalone_accounting::restore::standalone_restore_low_nofile_child",
        ])
        .output()
        .expect("run isolated low descriptor limit test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "lowers the process descriptor limit; run in isolation"]
fn standalone_restore_low_nofile_child() {
    use rustix::process::{Resource, getrlimit, setrlimit};

    let td = TempDir::new().expect("tempdir");
    let state = td.path();
    // More than 64 descriptors if every inactive journal and lock stays open.
    let mut sessions =
        tau_core::SessionStore::open_fixture(tau_config::settings::sessions_dir_of(state))
            .expect("sessions");
    sessions.record_session_meta("s1").expect("manifest");
    for i in 0..40 {
        let name = format!("inactive-{i}");
        seed_creation(&mut project_agent_fixture(state), &name, None);
        seed_in(&mut sessions, &name, false);
    }
    drop(sessions);
    let mut store = project_agent_fixture(state);
    seed_creation(&mut store, "parent", None);
    seed_creation(&mut store, "main", Some("parent"));
    append_seed_standalone_accounting(&mut store, "s1", "good", 101);
    drop(store);
    seed_member(state, "parent", true);
    seed_member(state, "main", false);

    // Keep one writer lock held so the accounting fact requires a live
    // checkpoint rather than a shared-lock EOF.
    let writer = File::open(state.join("agents/main/lock")).expect("writer lock");
    writer.try_lock().expect("exclusive lock");
    let mut limit = getrlimit(Resource::Nofile);
    limit.current = Some(limit.current.unwrap_or(64).min(64));
    setrlimit(Resource::Nofile, limit).expect("limit descriptors");
    for reason in [Resume, Initial] {
        let mut h = quiet_provider_harness_with_start_reason(state, reason).expect("cold restore");
        assert!(h.agent_runtime.agent_registry.roster_valid);
        assert!(h.native_history_complete_for_test());
        assert_eq!(
            h.session_runtime
                .current_session_state
                .token_usage
                .total
                .requests,
            1
        );
        assert_eq!(
            h.agent_runtime
                .agent_registry
                .cost_ledger
                .creator_subtree_cost(&crate::parse_agent_id("parent"))
                .as_picodollars(),
            101
        );
        File::open(state.join("agents/inactive-0/lock"))
            .expect("inactive lock")
            .try_lock()
            .expect("snapshot released");
        h.shutdown().expect("shutdown");
    }
}
