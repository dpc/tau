//! Cold cursor reconstruction includes terminal-owned automatic reservations.

use super::*;

/// Exercise an accepted off-branch prefix with real provider usage. Rejection
/// leaves either the outer finish or protected start owed while navigation is
/// admitted; recovery must close that decision without reusing its identity.
fn automatic_reservation_sequence(cut: &str, canceled: bool, ordinary_first: bool) {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let (mut h, cid) = reservation_fixture(&state, canceled, 100);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("decision".to_owned()))
        .expect("dispatch");
    let prompt = read_nth_prompt_created(&h, usize::from(canceled));
    // The canonical terminal is admitted, then the finish (or protected start)
    // encounters Full. Navigation below is another legal admitted publication.
    if cut != "started" {
        h.session_runtime
            .persistence_owner
            .as_ref()
            .expect("owner")
            .reject_admissions_after_for_test(if cut == "protected" { 2 } else { 1 }, 1);
    }
    if canceled {
        h.finalize_canceled_in_flight_prompt(&cid);
    } else {
        let mut response =
            provider_text_response(&prompt.agent_prompt_id, agent_id.clone(), "done");
        response.usage = Some(tau_proto::ProviderTokenUsage {
            prompt_sent_tokens: 250,
            response_received_tokens: 1,
            ..Default::default()
        });
        h.handle_provider_response_finished(response)
            .expect("terminal");
    }
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("records");
    let decision = records
        .iter()
        .find_map(|record| match &record.event {
            Event::ProviderResponseFinished(response) => {
                response.automatic_compaction_decision.clone()
            }
            Event::AgentPromptTerminated(terminated) => {
                terminated.automatic_compaction_decision.clone()
            }
            _ => None,
        })
        .expect("genuine terminal decision");
    let number = decision
        .transaction_id
        .to_string()
        .strip_prefix("ct-")
        .expect("ct")
        .parse::<u64>()
        .expect("number");
    if cut == "started" {
        assert_eq!(records.iter().filter(|record| matches!(&record.event,
            Event::AgentStandaloneCompactionStarted(started) if started.transaction_id == decision.transaction_id)).count(), 1);
        h.shutdown().expect("shutdown");
        wait_for_session_unlock(&state, "s1");
        rewrite_agent_records(&state, &agent_id, &records);
        drop(h);
        let mut restored =
            quiet_standalone_provider_harness_for_with_start_reason_storage_mode_and_hook(
                "s1",
                &state,
                tau_proto::SessionStartReason::Resume,
                crate::HarnessStorageMode::Durable,
                None,
            )
            .expect("resume");
        assert!(restored.next_prompt_index_from_log(agent_id.as_str()) > number);
        assert!(
            !event_log_events(&restored).iter().any(|event| matches!(
                event,
                Event::AgentPromptCreated(_) | Event::AgentStandaloneCompactionStarted(_)
            )),
            "uncertain started work must never be resent"
        );
        restored.shutdown().expect("shutdown");
        return;
    }
    let original_head = agent_tree_for_conversation(&h, &cid)
        .head()
        .map_or(tau_proto::AgentHead::Root, tau_proto::AgentHead::Node);
    assert!(
        !records
            .iter()
            .any(|record| matches!(&record.event, Event::AgentStandaloneCompactionStarted(_)))
    );
    h.handle_ui_navigate_tree(
        crate::harness::harness_connection_id(),
        tau_proto::UiNavigateTree {
            session_id: test_session_id("s1"),
            target_agent_id: Some(agent_id.clone()),
            target: tau_proto::UiTreeNavigationTarget::Root,
        },
    )
    .expect("navigate off branch");
    if cut != "protected" {
        h.retry_outer_turn_finish(&cid);
    }
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("prefix")
        .to_vec();
    let closures = records.iter().filter(|record| matches!(&record.event,
        Event::AgentStandaloneCompactionFailed(failed) if failed.transaction_id == decision.transaction_id
            && failed.reason == tau_proto::StandaloneCompactionFailureReason::StaleBranch)).count();
    assert_eq!(closures, usize::from(cut != "protected"));
    if cut != "live" {
        h.shutdown().expect("shutdown");
        wait_for_session_unlock(&state, "s1");
        rewrite_agent_records(&state, &agent_id, &records);
        h.session_runtime.agent_store =
            tau_core::AgentStore::open(state.join("agents")).expect("fallback");
        assert_eq!(
            h.session_runtime
                .agent_store
                .loaded_next_prompt_index(&agent_id),
            None
        );
        assert_eq!(h.next_prompt_index_from_log(agent_id.as_str()), number + 1);
        drop(h);
        h = quiet_standalone_provider_harness_for_with_start_reason_storage_mode_and_hook(
            "s1",
            &state,
            tau_proto::SessionStartReason::Resume,
            crate::HarnessStorageMode::Durable,
            None,
        )
        .expect("resume");
    }
    let cid = h
        .runtime_agent_id_for_target_agent(Some(agent_id.as_str()))
        .expect("loaded agent");
    h.publish_for_agent(
        &cid,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: agent_id.clone(),
            head: original_head,
        }),
    );
    if ordinary_first {
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("masking inference".to_owned()))
            .expect("ordinary");
        let next = event_log_events(&h)
            .into_iter()
            .filter_map(|event| match event {
                Event::AgentPromptCreated(prompt) => Some(prompt),
                _ => None,
            })
            .next_back()
            .expect("ordinary prompt");
        h.handle_provider_response_finished(provider_text_response(
            &next.agent_prompt_id,
            agent_id.clone(),
            "small answer",
        ))
        .expect("answer");
    }
    let before = event_log_events(&h).len();
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        test_session_id("s1"),
        Some(agent_id.as_str()),
    );
    h.retry_pending_agent_publications();
    h.retry_pending_agent_publications();
    let events = event_log_events(&h);
    let starts = events[before..]
        .iter()
        .filter_map(|event| match event {
            Event::AgentStandaloneCompactionStarted(started) => Some(started),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(starts.len(), 1, "exactly one admitted manual start");
    assert_eq!(
        starts[0].transaction_id.to_string(),
        format!("ct-{}", number + 1 + u64::from(ordinary_first))
    );
    // Closing a decision must not relax the reserved-ID validator. The same
    // otherwise valid manual claim with the closed ID remains forbidden.
    let mut reused = starts[0].clone();
    reused.transaction_id = decision.transaction_id.clone();
    let error = agent_tree_for_conversation(&h, &cid)
        .validate_event(&Event::AgentStandaloneCompactionStarted(reused))
        .expect_err("closed decision remains reserved");
    assert!(
        error
            .to_string()
            .contains("reserved by an automatic decision"),
        "{error}"
    );
    assert!(
        !h.prompt_coordination
            .compaction_runtime
            .rejected_ui_boundary_facts
            .contains_key(&cid)
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent_id.as_str())
        .expect("final records");
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(&record.event, Event::AgentManualCompactionRequested(_)))
            .count(),
        1
    );
    assert_eq!(records.iter().filter(|record| matches!(&record.event,
        Event::AgentStandaloneCompactionStarted(started) if started.transaction_id == starts[0].transaction_id)).count(), 1);
    assert_eq!(records.iter().filter(|record| matches!(&record.event,
        Event::AgentPromptStarted(started) if started.agent_prompt_id == starts[0].compact_prompt_id)).count(), 1);
    assert_eq!(records.iter().filter(|record| matches!(&record.event,
        Event::AgentStandaloneCompactionFailed(failed) if failed.transaction_id == decision.transaction_id
            && failed.reason == tau_proto::StandaloneCompactionFailureReason::StaleBranch)).count(), 1);
    assert!(!records.iter().any(|record| matches!(&record.event,
        Event::AgentStandaloneCompactionStarted(started) if started.transaction_id == decision.transaction_id)));
    h.shutdown().expect("shutdown");
}

/// Closed normal and canceled decisions remain reserved across normal
/// discovery.
#[test]
fn automatic_reservation_closed_cold_manual_start_is_fresh() {
    automatic_reservation_sequence("closed", false, false);
    automatic_reservation_sequence("closed", true, false);
}

/// Off-branch recovery may close a rejected protected start before allocating a
/// compact prompt; the terminal reservation must already advance its cursor.
#[test]
fn automatic_reservation_protected_start_cold_manual_start_is_fresh() {
    automatic_reservation_sequence("protected", false, false);
}

/// Live preparation already consumes the ID; ordinary inference before manual
/// work is a masking control, not a prescription for recovering a stuck
/// request.
#[test]
fn automatic_reservation_live_and_ordinary_first_controls() {
    automatic_reservation_sequence("live", false, false);
    automatic_reservation_sequence("closed", false, true);
}

/// A committed eager start already contributes its identity, but restoration
/// must not replay its uncertain provider work.
#[test]
fn automatic_reservation_started_restart_control() {
    automatic_reservation_sequence("started", false, false);
}

/// Start with genuine provider evidence and capture policy at materialization.
pub(super) fn reservation_fixture(
    state: &Path,
    canceled: bool,
    threshold: u64,
) -> (Harness, AgentId) {
    let mut h = quiet_provider_harness(state).expect("start");
    enable_test_role_tools(&mut h, &["self_info"]);
    enable_remote_compaction_for_test_model(&mut h);
    let info = h
        .provider_runtime
        .model_info
        .get_mut(&"test/model".into())
        .expect("model");
    info.supports_compaction = false;
    info.supports_standalone_compaction = true;
    let cid = ensure_test_user_agent(&mut h);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    // A canceled prompt must inherit an actual canonical usage observation,
    // not hand-written runtime counters.
    if canceled {
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("usage evidence".to_owned()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(&h, 0);
        let mut response =
            provider_text_response(&prompt.agent_prompt_id, agent_id.clone(), "prior answer");
        response.usage = Some(tau_proto::ProviderTokenUsage {
            prompt_sent_tokens: 250,
            response_received_tokens: 1,
            ..Default::default()
        });
        h.handle_provider_response_finished(response)
            .expect("prior response");
    }
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role")
        .compactions
        .insert(
            "reservation".to_owned(),
            tau_config::settings::CompactionPolicy {
                threshold: path_tau_config_settings::CompactionPolicyThreshold::Tokens(threshold),
                enable: true,
                when: tau_config::settings::ContextPolicyWhen {
                    idle: None,
                    at: path_tau_config_settings::ContextPolicyPoint::OuterTurnFinished,
                    statuses: Some(vec![tau_proto::AgentWorkStatusPhase::Done]),
                },
            },
        );

    (h, cid)
}

/// Failure is not a terminal decision. Escape during backoff uses the live
/// prompt snapshot once, including after rejection and restart at each cut.
#[test]
fn retry_cancellation_owns_automatic_finish_policy() {
    for post_tool in [false, true] {
        for matches in [false, true] {
            check_retry_cancellation(post_tool, matches);
        }
    }
}

fn check_retry_cancellation(post_tool: bool, matches: bool) {
    let td = TempDir::new().expect("tempdir");
    let state = td.path().join("state");
    let (mut h, cid) = reservation_fixture(&state, !post_tool, if matches { 100 } else { 300 });
    if !post_tool {
        h.install_internal_tool_handlers(vec![std::sync::Arc::new(RejectingStatusTool)]);
        h.config
            .available_roles
            .get_mut(&h.config.selected_role)
            .expect("role")
            .compactions
            .get_mut("reservation")
            .expect("policy")
            .when
            .statuses = Some(vec![tau_proto::AgentWorkStatusPhase::Unknown]);
        h.report_agent_work_status(
            &cid,
            crate::WorkStatusReport::new(
                tau_proto::AgentWorkStatusPhase::Working,
                "working".to_owned(),
            )
            .expect("report"),
        )
        .expect("status");
    }
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("decision".to_owned()))
        .expect("dispatch");
    if post_tool {
        let initial = read_nth_prompt_created(&h, 0);
        let mut response =
            provider_tool_response(&initial, "first", "self_info", CborValue::Map(Vec::new()));
        response.usage = Some(tau_proto::ProviderTokenUsage {
            prompt_sent_tokens: 250,
            response_received_tokens: 1,
            ..Default::default()
        });
        h.handle_provider_response_finished(response).expect("tool");
    }
    let failed = read_nth_prompt_created(&h, 1);
    let id = failed.agent_id;
    super::provider_retry::fail_transport(&mut h, id.clone(), &failed.agent_prompt_id);
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role")
        .compactions
        .clear();
    h.session_runtime
        .persistence_owner
        .as_ref()
        .expect("owner")
        .reject_admissions_after_for_test(0, 1);
    assert!(h.cancel_provider_retry(&cid, Some(&failed.agent_prompt_id)));
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .contains_key(&cid)
    );
    h.retry_pending_agent_publications();
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty()
    );
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(id.as_str())
        .expect("records")
        .to_vec();
    let tree = tau_core::AgentTree::try_from_events(id.clone(), &records).expect("cold");
    assert!(tree.pending_inference_retry().is_none());
    let at = records.iter().position(|r| {
        matches!(&r.event, Event::AgentPromptTerminated(term) if term.agent_prompt_id == failed.agent_prompt_id)
    }).expect("termination");
    let Event::AgentPromptTerminated(term) = &records[at].event else {
        unreachable!()
    };
    assert_eq!(term.automatic_compaction_decision.is_some(), matches);
    let suffix = &records[at..];
    assert_eq!(
        suffix
            .iter()
            .filter(|r| matches!(&r.event, Event::AgentOuterTurnFinished(_)))
            .count(),
        1
    );
    assert_eq!(
        suffix
            .iter()
            .filter(|r| matches!(&r.event, Event::AgentStandaloneCompactionStarted(_)))
            .count(),
        usize::from(matches)
    );
    h.shutdown().expect("shutdown");
    let Some(decision) = &term.automatic_compaction_decision else {
        return;
    };
    let txn = &decision.transaction_id;
    assert_eq!(automatic_policy_recovery_counts(suffix, txn), (1, 1, 1, 0));
    let mut bad = records[..=at].to_vec();
    bad[at].parent = tau_core::AgentEventParent::Root;
    assert!(tau_core::AgentTree::try_from_events(id.clone(), &bad).is_err());
    bad[at].parent = tau_core::AgentEventParent::InheritHead;
    assert!(tau_core::AgentTree::try_from_events(id.clone(), &bad).is_err());
    bad[at] = records[at].clone();
    let Event::AgentPromptTerminated(cancel) = &mut bad[at].event else {
        unreachable!()
    };
    cancel
        .automatic_compaction_decision
        .as_mut()
        .expect("decision")
        .model = "wrong/model".into();
    assert!(tau_core::AgentTree::try_from_events(id.clone(), &bad).is_err());
    let finish = records.iter().rposition(|r| {
        matches!(&r.event, Event::AgentOuterTurnFinished(f) if f.automatic_compaction_decision.as_ref() == Some(txn))
    }).expect("linked finish");
    for last in [at, finish] {
        wait_for_session_unlock(&state, "s1");
        rewrite_agent_records(&state, &id, &records[..=last]);
        let mut resumed =
            quiet_standalone_provider_harness_for_with_start_reason_storage_mode_and_hook(
                "s1",
                &state,
                tau_proto::SessionStartReason::Resume,
                crate::HarnessStorageMode::Durable,
                None,
            )
            .expect("restart");
        let repaired = resumed
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(id.as_str())
            .expect("records");
        assert_eq!(
            automatic_policy_recovery_counts(&repaired[at..], txn),
            (1, 1, 1, 0)
        );
        resumed.shutdown().expect("shutdown");
    }
}

/// A terminal parked before admission may lose its branch to navigation.
/// Cancellation must still retire debt without starting maintenance there.
#[test]
fn retry_cancellation_rechecks_selection_after_rejection() {
    let temp = TempDir::new().expect("tempdir");
    let (mut h, cid) = reservation_fixture(temp.path(), true, 100);
    let prior = h.selected_head_for_agent(&cid).expect("usage head");
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role")
        .compactions
        .insert(
            "idle".to_owned(),
            super::compaction_idle::idle_policy(20, 100),
        );
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("work".to_owned()))
        .expect("dispatch");
    let failed = read_nth_prompt_created(&h, 1);
    let id = failed.agent_id;
    super::provider_retry::fail_transport(&mut h, id.clone(), &failed.agent_prompt_id);
    h.session_runtime
        .persistence_owner
        .as_ref()
        .expect("owner")
        .reject_admissions_after_for_test(0, 1);
    assert!(h.cancel_provider_retry(&cid, Some(&failed.agent_prompt_id)));
    h.publish_event(
        None,
        Event::AgentHeadMoved(tau_proto::AgentHeadMoved {
            agent_id: id.clone(),
            head: prior,
        }),
    );
    h.retry_pending_agent_publications();
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(id.as_str())
        .expect("records");
    assert_eq!(records.iter().filter(|r| {
        matches!(&r.event, Event::AgentPromptTerminated(t) if t.automatic_compaction_decision.is_none())
    }).count(), 1);
    let cold = tau_core::AgentTree::from_events(id, &records);
    assert_eq!(cold.head(), prior.as_option());
    assert!(h.next_idle_compaction_deadline().is_none());
    assert!(
        h.prompt_coordination
            .prompt_runtime
            .pending_publish_completions
            .is_empty()
    );
    h.shutdown().expect("shutdown");
}

/// Restoring debt restores no policy snapshot. A new matching rule cannot
/// retroactively authorize paid work on the old failed attempt.
#[test]
fn retry_cancellation_after_restore_ignores_new_policy() {
    let temp = TempDir::new().expect("tempdir");
    let state = temp.path();
    let (mut h, cid) = reservation_fixture(state, true, 300);
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("work".to_owned()))
        .expect("dispatch");
    let failed = read_nth_prompt_created(&h, 1);
    let id = failed.agent_id;
    super::provider_retry::fail_transport(&mut h, id.clone(), &failed.agent_prompt_id);
    let mut policies = h.config.available_roles[&h.config.selected_role]
        .compactions
        .clone();
    policies.get_mut("reservation").expect("policy").threshold =
        path_tau_config_settings::CompactionPolicyThreshold::Tokens(100);
    let records = h
        .session_runtime
        .agent_store
        .snapshot_agent_events_for_test(id.as_str())
        .expect("records")
        .to_vec();
    h.shutdown().expect("shutdown");
    wait_for_session_unlock(state, "s1");
    rewrite_agent_records(state, &id, &records);
    let mut h = quiet_standalone_provider_harness_for_with_start_reason_storage_mode_and_hook(
        "s1",
        state,
        tau_proto::SessionStartReason::Resume,
        crate::HarnessStorageMode::Durable,
        None,
    )
    .expect("restart");
    let cid = h
        .runtime_agent_id_for_target_agent(Some(id.as_str()))
        .expect("agent");
    h.config
        .available_roles
        .get_mut(&h.config.selected_role)
        .expect("role")
        .compactions = policies;
    assert!(h.cancel_provider_retry(&cid, Some(&failed.agent_prompt_id)));
    assert_eq!(
        event_log_count(
            &h,
            |e| matches!(e, Event::AgentPromptTerminated(t) if t.automatic_compaction_decision.is_none())
        ),
        1
    );
    assert_eq!(
        event_log_count(&h, |e| matches!(
            e,
            Event::AgentStandaloneCompactionStarted(_)
        )),
        0
    );
    h.shutdown().expect("shutdown");
}
