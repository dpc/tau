//! Canonical-main bootstrap admission, independent of ordinary UI creation.

use super::*;
use crate::agent::PendingPrompt;
use crate::debug_log::DebugEventLog;

/// A worker can predate main, and a second main demand is not another
/// session start. Cold resume must record the new settings exactly once,
/// without rewriting the first installation.
#[test]
fn timer_presets_follow_main_across_real_start_and_resume() {
    let td = TempDir::new().expect("tempdir");
    let config_dir = td.path().join("config");
    let state_dir = td.path().join("state");
    std::fs::create_dir(&config_dir).expect("create config dir");
    let launch = |reason| {
        echo_harness_with_dirs_and_start_reason(
            "preset-lifecycle",
            &state_dir,
            tau_config::settings::TauDirs {
                config_dir: Some(config_dir.clone()),
                state_dir: Some(state_dir.clone()),
            },
            reason,
            crate::HarnessStorageMode::Durable,
        )
        .expect("launch preset session")
    };
    let config = config_dir.join("harness.yaml");
    std::fs::write(&config, "timers:\n  morning: { daily_time: '07:15', on_resume: false, message: initial }\n  resumed: { delay_seconds: 10, on_start: false, message: resumed }\n").expect("write timer config");
    let mut h = launch(tau_proto::SessionStartReason::Initial);
    let role = h.config.selected_role.clone();
    configure_main_role(&mut h, &role);
    let worker = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    let main = h
        .ensure_main_agent()
        .expect("resolve main")
        .expect("main agent");
    assert_ne!(worker, main);
    assert_eq!(
        h.ensure_main_agent().expect("resolve main").as_ref(),
        Some(&main)
    );
    let facts = |h: &mut Harness, id: &tau_proto::AgentId| {
        h.session_runtime
            .agent_store
            .snapshot_agent_events_for_test(id.as_str())
            .expect("read agent journal")
            .into_iter()
            .filter_map(|record| match record.event {
                Event::AgentTimerPresetsApplied(applied) => Some(applied),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let first = facts(&mut h, &main);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].timers.keys().collect::<Vec<_>>(), ["morning"]);
    assert_eq!(first[0].previous_end, None);
    assert!(facts(&mut h, &worker).is_empty());
    let marker = h.sessions_dir().join("preset-lifecycle/timer-clean-stop");
    h.shutdown().expect("clean shutdown");
    drop(h);
    let clock = tau_proto::UnixMicros::new(u64::from_le_bytes(
        std::fs::read(&marker)
            .expect("read timer clock")
            .try_into()
            .expect("eight byte timer clock"),
    ));
    let observer = Arc::new(Mutex::new(None));
    let observed = observer.clone();
    let mut h = echo_harness_with_dirs_start_reason_and_hook(
        "preset-lifecycle",
        &state_dir,
        tau_config::settings::TauDirs {
            config_dir: Some(config_dir.clone()),
            state_dir: Some(state_dir.clone()),
        },
        tau_proto::SessionStartReason::Resume,
        crate::HarnessStorageMode::Durable,
        Some(Box::new(move |h| {
            let sink = connect_test_tool(h, "timer-observer");
            h.runtime_io.bus.set_protocol_version(
                &crate::test_connection_id("timer-observer"),
                tau_proto::PROTOCOL_VERSION,
            );
            let selectors = vec![EventSelector::Exact(
                tau_proto::EventName::AGENT_TIMER_PRESETS_APPLIED,
            )];
            h.complete_subscription(
                &crate::test_connection_id("timer-observer"),
                selectors.clone(),
                selectors.clone(),
            )
            .expect("subscribe timer observer");
            h.handle_extension_event(
                "timer-observer",
                TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                    selectors,
                    priority: InterceptionPriority::new(0),
                })),
            )
            .expect("register interceptor");
            *observed.lock().expect("observer mutex") = Some(sink);
        })),
    )
    .expect("resume session");
    let sink = observer
        .lock()
        .expect("observer mutex")
        .take()
        .expect("installed observer");
    assert!(sink.lock().expect("observer frames").iter().any(|routed| matches!(&routed.frame,
        HarnessOutputMessage::Deliver(delivery) if matches!(delivery.event(), Event::AgentReplayComplete(done)
            if done.agent_id == main && done.timer_presets_pending))));
    assert_eq!(
        facts(&mut h, &main),
        first,
        "parked install has not committed"
    );
    h.handle_extension_event(
        "timer-observer",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("pass mandatory installation");
    assert_eq!(
        h.ensure_main_agent().expect("find main").as_ref(),
        Some(&main)
    );
    let mut resumed = facts(&mut h, &main);
    assert_eq!(resumed.len(), 2);
    assert_eq!(resumed[0], first[0]);
    assert_eq!(resumed[1].previous_end, Some(clock));
    assert!(!marker.exists(), "a prior run's clock is not reusable");
    assert_eq!(resumed[1].timers.keys().collect::<Vec<_>>(), ["resumed"]);
    assert!(facts(&mut h, &worker).is_empty());
    h.shutdown().expect("clean shutdown");
    drop(h);
    // No durable clock survived (legacy/crash), or the clock is unreadable.
    // Neither last agent activity nor a previous application implies an end.
    for corrupt in [false, true] {
        if corrupt {
            std::fs::write(&marker, b"bad").expect("write corrupt marker");
        } else {
            std::fs::remove_file(&marker).expect("remove marker");
        }
        let mut h = launch(tau_proto::SessionStartReason::Resume);
        let current = facts(&mut h, &main);
        let [installation] = current
            .strip_prefix(resumed.as_slice())
            .expect("prior preset facts must remain unchanged")
        else {
            panic!("each resume must append exactly one preset fact (corrupt clock: {corrupt})");
        };
        assert_eq!(installation.previous_end, None);
        assert_eq!(installation.timers.keys().collect::<Vec<_>>(), ["resumed"]);
        resumed = current;
        h.shutdown().expect("shutdown resumed session");
    }
}

/// Old prefix subscribers get their ordinary replay boundary, but neither the
/// new journal fact nor the interception request. A closed journal generation
/// must release replayed timers without publishing a successful installation.
#[test]
fn timer_preset_skew_and_closed_journal_release() {
    let td = TempDir::new().expect("tempdir");
    let mut h = echo_harness(td.path()).expect("start durable harness");
    let role = h.config.selected_role.clone();
    configure_main_role(&mut h, &role);
    let main = h
        .ensure_main_agent()
        .expect("resolve main")
        .expect("main agent");
    let selectors = vec![EventSelector::Prefix("agent.timer_presets".into())];
    let observe = |h: &mut Harness, id: &str, version| {
        let sink = connect_test_tool(h, id);
        let id = crate::test_connection_id(id);
        h.runtime_io.bus.set_protocol_version(&id, version);
        h.complete_subscription(&id, selectors.clone(), selectors.clone())
            .expect("subscribe timer observer");
        drive_harness_until_history_complete(h);
        sink
    };
    let legacy = tau_proto::ProtocolVersion::new(28, 0);
    let old = observe(&mut h, "legacy", legacy);
    h.handle_extension_event(
        "legacy",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: selectors.clone(),
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register legacy interceptor");
    let current = observe(&mut h, "current", tau_proto::PROTOCOL_VERSION);
    let schedule = |h: &mut Harness| {
        h.session_runtime.pending_timer_presets.insert(
            "daily".into(),
            serde_json::from_value(serde_json::json!({"daily_time":"09:00","message":"reminder"}))
                .expect("valid daily preset"),
        );
        h.publish_pending_timer_presets(&main);
    };
    reject_next_semantic_admission(&h);
    schedule(&mut h);
    assert!(h.session_runtime.retry_timer_presets);
    h.handle_publication_capacity_ready();
    let late = observe(&mut h, "legacy-late", legacy);
    let current_late = observe(&mut h, "current-late", tau_proto::PROTOCOL_VERSION);
    assert!(current_late.lock().expect("replay frames").iter().any(|f| {
        f.frame
            .as_delivery()
            .is_some_and(|d| d.replay && matches!(d.event(), Event::AgentTimerPresetsApplied(_)))
    }));
    let lease = h
        .session_runtime
        .agent_store
        .managed_persistence_lease(&main)
        .expect("main journal lease");
    h.session_runtime
        .persistence_owner
        .as_ref()
        .expect("durable persistence owner")
        .release(&[lease], Duration::from_secs(5))
        .expect("release journal generation");
    schedule(&mut h);
    let messages = current.lock().expect("current frames");
    assert_eq!(
        messages
            .iter()
            .filter(|f| matches!(
                f.frame.delivered_event(),
                Some(Event::AgentTimerPresetsApplied(_))
            ))
            .count(),
        1
    );
    assert!(messages.iter().any(|f| matches!(f.frame.delivered_event(),Some(Event::AgentTimerPresetsAbandoned(a)) if a.agent_id == main)));
    for sink in [old, late] {
        let messages = sink.lock().expect("legacy frames");
        assert!(messages.iter().any(|f| matches!(
            f.frame.delivered_event(),
            Some(Event::AgentReplayComplete(_))
        )));
        assert!(messages.iter().all(|f| !matches!(
            f.frame,
            HarnessOutputMessage::InterceptRequest(_)
        ) && !matches!(
            f.frame.delivered_event(),
            Some(Event::AgentTimerPresetsApplied(_) | Event::AgentTimerPresetsAbandoned(_))
        )));
    }
}

/// Register the same private, literal create request used by the serve worker.
fn bootstrap_request(h: &mut Harness, id: &str) -> tau_proto::UiCreateAgent {
    let request_id = format!("bootstrap-{id}");
    h.register_bootstrap_create(request_id.clone(), id.to_owned());
    tau_proto::UiCreateAgent {
        response_schema: None,
        request_id,
        session_id: h.session_runtime.current_session_id.clone(),
        role: h.bootstrap_role().expect("bootstrap role"),
        model_override: None,
        effort_override: None,
        metadata: Vec::new(),
        initial_prompt: Some(format!("literal bootstrap {id}\n")),
        literal: true,
        message_class: tau_proto::PromptMessageClass::User,
        originator: tau_proto::PromptOriginator::User,
        ctx_id: Some(format!("bootstrap-{id}-prompt")),
        parent_agent: None,
        ephemeral: false,
    }
}

fn bootstrap(h: &mut Harness, id: &str) {
    let request = bootstrap_request(h, id);
    h.handle_ui_create_agent_from(&crate::test_connection_id("bootstrap-ui"), request)
        .expect("bootstrap admission");
}

/// UI/peer-first and bootstrap-first demand select the same main; subsequent
/// generations reuse it and ordinary same-role creation remains independent.
#[test]
fn canonical_bootstrap_reuses_main_and_preserves_ordinary_creation() {
    for main_first in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        configure_main_role(&mut h, "engineer");
        let existing = main_first.then(|| h.ensure_main_agent().expect("ensure").expect("main"));
        bootstrap(&mut h, "v1");
        let main = h.main_agent_id().cloned().expect("canonical binding");
        assert!(existing.is_none_or(|existing| existing == main));
        assert_eq!(
            h.ensure_main_agent().expect("UI/peer demand"),
            Some(main.clone())
        );
        assert_eq!(
            h.bootstrap_agent_for_id("v1").expect("marker"),
            Some(main.clone())
        );
        bootstrap(&mut h, "v1");
        bootstrap(&mut h, "v2");
        assert_eq!(
            h.bootstrap_agent_for_id("v2").expect("marker"),
            Some(main.clone())
        );
        assert_eq!(h.agent_runtime.agent_registry.agents.len(), 1);
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(main.as_str())
            .expect("journal");
        assert!(records.iter().any(|record| matches!(&record.event,
            Event::AgentPromptSubmitted(prompt) if prompt.text == "literal bootstrap v1\n"
                && prompt.agent_id == main)));
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(&record.event,
            Event::AgentMetadataSet(set) if set.key.as_str() == "tau.bootstrap_prompt.v1"))
                .count(),
            1
        );
        let worker =
            h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), "engineer");
        assert_ne!(worker, main);
        assert_eq!(h.main_agent_id(), Some(&main));
        h.shutdown().expect("shutdown");
        drop(h);
        let mut resumed = quiet_provider_harness_with_start_reason(
            td.path(),
            tau_proto::SessionStartReason::Resume,
        )
        .expect("resume");
        assert_eq!(resumed.main_agent_id(), Some(&main));
        for id in ["v1", "v2"] {
            assert_eq!(
                resumed.bootstrap_agent_for_id(id).expect("cold admission"),
                Some(main.clone())
            );
        }
        resumed.shutdown().expect("shutdown resumed");
    }
}

/// An intercepted main load is shared by bootstrap and concurrent UI/peer
/// demand; bootstrap cannot publish admission before the binding commits.
#[test]
fn canonical_bootstrap_waits_for_shared_main_candidate() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    connect_test_tool(&mut h, "bootstrap-gate");
    h.handle_extension_event(
        "bootstrap-gate",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::SESSION_AGENT_LOADED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept main membership");
    bootstrap(&mut h, "shared");
    assert!(h.main_agent_id().is_none());
    assert!(
        h.bootstrap_agent_for_id("shared")
            .expect("no admission")
            .is_none()
    );
    let candidate = h
        .ensure_main_agent()
        .expect("concurrent demand")
        .expect("candidate");
    assert_eq!(h.agent_runtime.agent_registry.agents.len(), 1);
    h.handle_extension_event(
        "bootstrap-gate",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release membership");
    assert_eq!(h.main_agent_id(), Some(&candidate));
    assert_eq!(
        h.bootstrap_agent_for_id("shared").expect("admission"),
        Some(candidate)
    );
    assert!(h.ui_runtime.pending_main_bootstrap.is_none());
    h.shutdown().expect("shutdown");
}

/// A crash before marker acceptance leaves the generation eligible; a crash
/// after marker acceptance but before interaction/prompt never reconstructs
/// work.
#[test]
fn canonical_bootstrap_restart_cuts_do_not_reconstruct_admitted_work() {
    for marker_committed in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        configure_main_role(&mut h, "engineer");
        let main = h.ensure_main_agent().expect("ensure").expect("main");
        connect_test_tool(&mut h, "bootstrap-gate");
        h.handle_extension_event(
            "bootstrap-gate",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(if marker_committed {
                    tau_proto::EventName::AGENT_USER_INTERACTION_RECORDED
                } else {
                    tau_proto::EventName::AGENT_METADATA_SET
                })],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("intercept bootstrap phase");
        bootstrap(&mut h, "cut");
        assert_eq!(
            h.bootstrap_agent_for_id("cut").expect("live marker"),
            marker_committed.then_some(main.clone())
        );
        let records = h
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(main.as_str())
            .expect("journal");
        assert!(!records.iter().any(|record| matches!(
            record.event,
            Event::AgentPromptSubmitted(_) | Event::AgentUserInteractionRecorded(_)
        )));
        h.shutdown().expect("shutdown at publication cut");
        drop(h);
        let mut resumed = quiet_provider_harness_with_start_reason(
            td.path(),
            tau_proto::SessionStartReason::Resume,
        )
        .expect("cold resume");
        assert_eq!(
            resumed.bootstrap_agent_for_id("cut").expect("cold marker"),
            marker_committed.then_some(main.clone())
        );
        let records = resumed
            .session_runtime
            .agent_store
            .snapshot_agent_events_for_test(main.as_str())
            .expect("cold journal");
        assert!(!records.iter().any(|record| matches!(
            record.event,
            Event::AgentPromptSubmitted(_) | Event::AgentUserInteractionRecorded(_)
        )));
        resumed.shutdown().expect("shutdown resumed");
    }
}

/// Explicit conflicting startup roles fail before creating any agent, while
/// the retained main's role wins over a changed priority configuration.
#[test]
fn canonical_bootstrap_role_conflicts_fail_without_creating_agents() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    h.config.accepted_harness_settings.startup_role = Some("other".to_owned());
    assert!(h.bootstrap_role().is_err());
    assert!(h.agent_runtime.agent_registry.agents.is_empty());
    h.config.accepted_harness_settings.startup_role = None;
    assert_eq!(h.bootstrap_role().expect("implicit role"), "engineer");
    let main = h.ensure_main_agent().expect("ensure").expect("main");
    configure_main_role(&mut h, "no-longer-configured");
    assert_eq!(h.bootstrap_role().expect("retained main role"), "engineer");
    assert_eq!(h.main_agent_id(), Some(&main));
    h.shutdown().expect("shutdown");
}

/// Ordinary metadata clients cannot forge or clear restart suppression, and
/// invalid retained admission metadata fails closed rather than rerunning work.
#[test]
fn canonical_bootstrap_admission_metadata_is_reserved_and_validated() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("ensure").expect("main");
    let key = tau_proto::AgentMetadataKey::new("tau.bootstrap_prompt.reserved");
    let set = tau_proto::AgentMetadataSet {
        agent_id: main.clone(),
        key: key.clone(),
        value: CborValue::Bool(true),
        inheritable: false,
        mutation_id: None,
    };
    assert!(h.validate_agent_metadata_set(&set).is_err());
    assert!(
        h.validate_agent_metadata_unset(&tau_proto::AgentMetadataUnset {
            agent_id: main.clone(),
            key: key.clone(),
        })
        .is_err()
    );
    assert!(
        h.validate_initial_agent_metadata(&[tau_proto::AgentInitialMetadata {
            key,
            value: CborValue::Bool(true),
            inheritable: false,
        }])
        .is_err()
    );
    h.publish_event(
        None,
        Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
            value: CborValue::Bool(false),
            ..set.clone()
        }),
    );
    assert!(h.bootstrap_agent_for_id("reserved").is_err());
    h.publish_event(
        None,
        Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
            inheritable: true,
            ..set
        }),
    );
    assert!(h.bootstrap_agent_for_id("reserved").is_err());
    assert_eq!(
        h.bootstrap_agent_for_id("other")
            .expect("independent generation"),
        None
    );
    h.shutdown().expect("shutdown");
}

/// A delayed main initialization failure rejects bootstrap and retires its
/// pending owner instead of hanging admission or creating a fallback agent.
#[test]
fn canonical_bootstrap_main_failure_releases_pending_admission() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let client = connect_test_client(&mut h, "bootstrap-ui", tau_proto::ClientKind::Ui);
    connect_test_tool(&mut h, "bootstrap-gate");
    h.handle_extension_event(
        "bootstrap-gate",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::SESSION_AGENT_LOADED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("hold membership");
    bootstrap(&mut h, "failed");
    h.config
        .available_roles
        .get_mut("engineer")
        .expect("role")
        .required_skills = vec!["missing-bootstrap-main-skill".into()];
    h.handle_extension_event(
        "bootstrap-gate",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("release membership");
    assert!(h.ui_runtime.pending_main_bootstrap.is_none());
    assert!(
        h.bootstrap_agent_for_id("failed")
            .expect("no marker")
            .is_none()
    );
    assert!(client.lock().expect("client").iter().any(
        |frame| matches!(peel_inner_event(&frame.frame), Some(Event::UiCreateAgentResult(result))
            if matches!(result.outcome, tau_proto::UiCreateAgentOutcome::Rejected { .. }))
    ));
    h.shutdown().expect("shutdown");
}

/// Bootstrap folded into a busy main's tool continuation labels that exact
/// materialization, rather than losing correlation when eager assignment is
/// removed.
#[test]
fn canonical_bootstrap_tool_fold_preserves_prompt_correlation() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("ensure").expect("main");
    h.dispatch_prompt_for_agent(&main, PendingPrompt::human_ui("existing turn".to_owned()))
        .expect("existing input");
    let first = read_nth_prompt_created(&h, 0);
    assert!(
        h.agent_runtime.agent_registry.agents[&main]
            .dispatch
            .next_prompt
            .is_none()
    );
    bootstrap(&mut h, "busy");
    assert!(
        h.agent_runtime.agent_registry.agents[&main]
            .dispatch
            .next_prompt
            .is_none(),
        "queued bootstrap cannot label an unrelated materialization"
    );
    h.handle_provider_response_finished(dispatch::provider_tool_response(
        &first,
        "busy-status",
        "status",
        CborValue::Map(vec![
            (
                CborValue::Text("state".into()),
                CborValue::Text("working".into()),
            ),
            (
                CborValue::Text("task_name".into()),
                CborValue::Text("finish existing turn".into()),
            ),
        ]),
    ))
    .expect("complete tool round and fold bootstrap");
    let folded = read_nth_prompt_created(&h, 1);
    assert_eq!(folded.ctx_id.as_deref(), Some("bootstrap-busy-prompt"));
    assert!(event_log_events(&h).iter().any(|event| matches!(event,
        Event::AgentPromptSteered(prompt) if prompt.ctx_id.as_deref() == Some("bootstrap-busy-prompt")
            && prompt.text == "literal bootstrap busy\n")));
    h.shutdown().expect("shutdown");
}

/// A bootstrap on an idle main with completed output is fresh, not delayed by
/// responses that predate the bootstrap's acceptance.
#[test]
fn canonical_bootstrap_uses_existing_main_response_baseline() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("ensure").expect("main");
    h.dispatch_prompt_for_agent(&main, PendingPrompt::human_ui("prior input".to_owned()))
        .expect("prior input");
    let first = read_nth_prompt_created(&h, 0);
    h.handle_provider_response_finished(dispatch::provider_text_response(
        &first.agent_prompt_id,
        main.clone(),
        "prior completed output",
    ))
    .expect("finish prior response");
    assert!(
        h.agent_runtime.agent_registry.agents[&main]
            .dispatch
            .visible_response_generation
            > 0
    );
    bootstrap(&mut h, "fresh");
    assert!(event_log_events(&h).iter().any(|event| matches!(event,
        Event::AgentPromptSubmitted(prompt) if prompt.ctx_id.as_deref() == Some("bootstrap-fresh-prompt")
            && !prompt.delayed)));
    h.shutdown().expect("shutdown");
}

/// Malformed private bootstrap requests fail before main construction or
/// installation of an admission owner, rather than panicking later.
#[test]
fn canonical_bootstrap_missing_prompt_rejects_before_main_creation() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    configure_main_role(&mut h, "engineer");
    let client = connect_test_client(&mut h, "bootstrap-ui", tau_proto::ClientKind::Ui);
    h.register_bootstrap_create("missing".to_owned(), "missing".to_owned());
    h.handle_ui_create_agent_from(
        &crate::test_connection_id("bootstrap-ui"),
        tau_proto::UiCreateAgent {
            response_schema: None,
            request_id: "missing".to_owned(),
            session_id: h.session_runtime.current_session_id.clone(),
            role: "engineer".to_owned(),
            model_override: None,
            effort_override: None,
            metadata: Vec::new(),
            initial_prompt: None,
            literal: true,
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
            parent_agent: None,
            ephemeral: false,
        },
    )
    .expect("directed rejection");
    assert!(h.main_agent_id().is_none());
    assert!(h.agent_runtime.agent_registry.agents.is_empty());
    assert!(h.ui_runtime.pending_main_bootstrap.is_none());
    assert!(client.lock().expect("client").iter().any(
        |frame| matches!(peel_inner_event(&frame.frame), Some(Event::UiCreateAgentResult(result))
            if matches!(result.outcome, tau_proto::UiCreateAgentOutcome::Rejected { .. }))
    ));
    h.shutdown().expect("shutdown");
}

#[test]
fn bootstrap_rejection_consumes_registration_and_replies_once() {
    for validation_failure in [true, false] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let client = connect_test_client(&mut h, "bootstrap-ui", tau_proto::ClientKind::Ui);
        let mut request = bootstrap_request(&mut h, "v1");
        let expected = if validation_failure {
            request.ctx_id = None;
            tau_proto::UiCreateAgentRejection::InvalidRequestId
        } else {
            h.agent_runtime.agent_registry.roster_valid = false;
            tau_proto::UiCreateAgentRejection::CreationFailed
        };
        h.handle_ui_create_agent_from(&crate::test_connection_id("bootstrap-ui"), request)
            .expect("directed rejection");
        assert!(h.ui_runtime.pending_bootstrap_creates.is_empty());
        assert!(h.agent_runtime.agent_registry.agents.is_empty());
        let frames = client.lock().expect("client");
        let results = frames
            .iter()
            .filter_map(|frame| match peel_inner_event(&frame.frame) {
                Some(Event::UiCreateAgentResult(result)) => Some(result),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].request_id, "bootstrap-v1");
        assert!(matches!(&results[0].outcome,
            tau_proto::UiCreateAgentOutcome::Rejected {reason, agent_id: None, ..} if reason == &expected));
    }
}

#[test]
fn ordinary_bootstrap_requires_committed_membership_before_prompt_admission() {
    for reject in [false, true] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        let client = connect_test_client(&mut h, "bootstrap-ui", tau_proto::ClientKind::Ui);
        connect_test_tool(&mut h, "bootstrap-gate");
        h.handle_extension_event(
            "bootstrap-gate",
            TestProtocolItem::Message(TestMessage::Intercept(Intercept {
                selectors: vec![EventSelector::Exact(
                    tau_proto::EventName::SESSION_AGENT_LOADED,
                )],
                priority: InterceptionPriority::new(0),
            })),
        )
        .expect("hold membership");
        bootstrap(&mut h, "v1");
        let agent = h
            .bootstrap_agent_for_id("v1")
            .expect("live scan")
            .expect("pending agent");
        assert!(
            !h.agent_runtime
                .agent_registry
                .roster_loaded
                .contains(&agent)
        );
        assert!(client.lock().expect("client").iter().all(|frame| !matches!(
            peel_inner_event(&frame.frame),
            Some(Event::UiCreateAgentResult(_))
        )));
        if reject {
            reject_next_semantic_admission(&h);
        }
        h.handle_extension_event(
            "bootstrap-gate",
            TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
                action: InterceptAction::Pass(None),
            })),
        )
        .expect("release membership");
        let results = client
            .lock()
            .expect("client")
            .iter()
            .filter_map(|frame| match peel_inner_event(&frame.frame) {
                Some(Event::UiCreateAgentResult(result)) => Some(result.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].request_id, "bootstrap-v1");
        assert_eq!(
            h.agent_runtime
                .agent_registry
                .roster_loaded
                .contains(&agent),
            !reject
        );
        let events = event_log_events(&h);
        assert_eq!(
            events
                .iter()
                .any(|e| matches!(e, Event::SessionAgentLoaded(_))),
            !reject
        );
        assert_eq!(
            events
                .iter()
                .any(|e| matches!(e, Event::AgentUserInteractionRecorded(_))),
            !reject
        );
        if reject {
            assert!(matches!(&results[0].outcome,
                tau_proto::UiCreateAgentOutcome::Rejected {
                    reason: tau_proto::UiCreateAgentRejection::InitialPromptFailed,
                    agent_id: Some(id), ..
                } if id == &agent));
            assert!(!events.iter().any(|e| matches!(
                e,
                Event::AgentPromptQueued(_) | Event::AgentPromptSubmitted(_)
            )));
        } else {
            assert!(matches!(&results[0].outcome,
                tau_proto::UiCreateAgentOutcome::Created {
                    agent_id: id, initial_prompt: tau_proto::UiCreateAgentInitialPrompt::Queued
                } if id == &agent));
        }
        h.shutdown().expect("shutdown");
        drop(h);
        let resumed = quiet_provider_harness_with_start_reason(
            td.path(),
            tau_proto::SessionStartReason::Resume,
        )
        .expect("resume");
        assert_eq!(
            resumed.bootstrap_agent_for_id("v1").expect("cold scan"),
            (!reject).then_some(agent)
        );
    }
}

#[test]
fn bootstrap_checks_committed_members_missing_from_partial_restore() {
    for (with_main, unload) in [(false, false), (true, false), (false, true)] {
        let td = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(td.path()).expect("harness");
        bootstrap(&mut h, "v1");
        let agent = h
            .bootstrap_agent_for_id("v1")
            .expect("live scan")
            .expect("ordinary bootstrap");
        let journal = h
            .session_runtime
            .agent_store
            .agents_dir()
            .join(agent.as_str())
            .join("events.cbor");
        if with_main {
            configure_main_role(&mut h, "engineer");
            h.prepare_serve_main().expect("install main");
        }
        if unload {
            h.publish_event(
                None,
                Event::SessionAgentUnloaded(tau_proto::SessionAgentUnloaded {
                    session_id: h.session_runtime.current_session_id.clone(),
                    agent_id: agent.clone(),
                }),
            );
        }
        h.shutdown().expect("shutdown");
        drop(h);
        // Removing the file entirely already invalidates the accounting
        // snapshot. An empty leased journal leaves the roster valid but
        // offers no creation record. Keep unloaded history intact.
        if !unload {
            std::fs::write(&journal, []).expect("empty ordinary journal");
        }
        let mut resumed = quiet_provider_harness_with_start_reason(
            td.path(),
            tau_proto::SessionStartReason::Resume,
        )
        .expect("partial resume");
        resumed
            .prepare_serve_main()
            .expect("serve without bootstrap");
        assert_eq!(resumed.main_agent_id().is_some(), with_main);
        let registry = &resumed.agent_runtime.agent_registry;
        assert!(registry.roster_valid);
        assert_eq!(registry.roster_loaded.contains(&agent), !unload);
        assert!(!registry.session_loaded.contains(&agent));
        if unload {
            assert_eq!(
                resumed
                    .bootstrap_agent_for_id("v1")
                    .expect("unloaded member excluded"),
                None
            );
            continue;
        }
        for generation in ["v1", "v2"] {
            let result = crate::daemon::spawn_bootstrap_client(
                &mut resumed,
                td.path().join("socket"),
                crate::daemon::BootstrapPromptOptions {
                    prompt_file: &td.path().join("missing-prompt"),
                    id: &generation.parse().expect("bootstrap id"),
                },
            );
            let err = result.expect_err("must fail synchronously before reading prompt");
            assert!(err.to_string().contains(agent.as_str()), "{err}");
            assert!(resumed.ui_runtime.pending_bootstrap_creates.is_empty());
            assert_eq!(
                resumed.agent_runtime.agent_registry.agents.len(),
                usize::from(with_main)
            );
        }
    }
}

#[test]
fn bootstrap_rejects_mixed_legacy_and_main_owners() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    bootstrap(&mut h, "v1");
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("ensure").expect("main");
    h.publish_event(
        None,
        Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
            agent_id: main,
            key: tau_proto::AgentMetadataKey::new("tau.bootstrap_prompt.v1"),
            value: CborValue::Bool(true),
            inheritable: false,
            mutation_id: None,
        }),
    );
    assert!(h.bootstrap_agent_for_id("v1").is_err());
}

/// Editing a recalled bootstrap still returns its literal text to subscribers
/// without copying the text into debug diagnostics.
#[test]
fn queued_recall_redacts_bootstrap_debug_row() {
    let td = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(td.path()).expect("harness");
    let debug_dir = td.path().join("debug");
    h.runtime_io.debug_log = Some(DebugEventLog::open(&debug_dir).expect("debug log"));
    configure_main_role(&mut h, "engineer");
    let main = h.ensure_main_agent().expect("ensure").expect("main");
    h.dispatch_prompt_for_agent(&main, PendingPrompt::human_ui("existing turn".to_owned()))
        .expect("existing input");
    bootstrap(&mut h, "busy");
    h.handle_recall_queued_prompt(&tau_proto::UiRecallQueuedPrompt {
        session_id: h.session_runtime.current_session_id.clone(),
        target_agent_id: Some(durable_agent_id_for_conversation(&h, &main)),
        recall_intent: None,
    });
    assert!(event_log_events(&h).iter().any(|event| matches!(event,
        Event::AgentPromptRecalled(row) if row.text == "literal bootstrap busy\n"
    )));
    let jsonl = std::fs::read_to_string(debug_dir.join("events.jsonl")).expect("debug log");
    assert!(
        jsonl
            .lines()
            .any(|line| line.contains("agent.prompt_recalled")
                && line.contains("bootstrap-prompt-redacted"))
    );
    assert!(!jsonl.contains("literal bootstrap busy"));
    h.shutdown().expect("shutdown");
}
