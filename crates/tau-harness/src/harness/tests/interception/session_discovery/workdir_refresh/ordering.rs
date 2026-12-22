//! Commit ordering across discovery installation, capacity and initial load.

use super::*;

fn load(h: &mut Harness) -> AgentId {
    let role = h.config.selected_role.clone();
    let cid = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    durable_agent_id_for_conversation(h, &cid)
}

fn setup(tmp: &TempDir) -> Harness {
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(&mut h, "one", "one", tau_proto::ClientKind::Tool);
    register_discovery_test_provider(&mut h, "one");
    h
}

fn bind(h: &mut Harness, agent: &AgentId, tmp: &TempDir) {
    bind_source(
        h,
        agent,
        "one",
        skill(&tmp.path().join("user.md"), "user", None),
        skill(&tmp.path().join("old.md"), "old", None),
    );
}

fn pass(h: &mut Harness) {
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    h.handle_extension_event(
        "snapshot-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("pass");
}

fn write_metadata(h: &mut Harness, agent: &AgentId, key: &str) {
    h.handle_extension_event_inner(
        &crate::test_connection_id("one"),
        Event::AgentMetadataSetRequest(tau_proto::AgentMetadataSet {
            agent_id: agent.clone(),
            key: tau_proto::AgentMetadataKey::new(key),
            value: tau_proto::CborValue::Text("/latest".into()),
            mutation_id: None,
            inheritable: true,
        }),
    )
    .expect("request");
}

fn installed(h: &Harness, agent: &AgentId) -> Vec<u64> {
    h.session_runtime
        .agent_store
        .snapshot_agent_events_for_test(agent.as_str())
        .expect("records")
        .iter()
        .filter_map(|r| match &r.event {
            Event::AgentInitializationContextSet(context) => Some(context.discovery_revision),
            _ => None,
        })
        .collect()
}

/// A refused intercepted setter cannot trigger a scan, survive replay or
/// send a late failure to a replacement instance.
#[test]
fn rejected_workdir_set_has_no_discovery_or_replay_effect() {
    let tmp = TempDir::new().expect("state");
    let mut h = setup(&tmp);
    let id = load(&mut h);
    bind(&mut h, &id, &tmp);
    ready_source(&mut h, &id, "one");
    connect_snapshot_interceptor(&mut h, tau_proto::EventName::AGENT_METADATA_SET);
    let key = tau_proto::AgentMetadataKey::new("ext_one_cwd");
    let source = crate::test_connection_id("one");
    h.handle_extension_event_inner(
        &source,
        Event::AgentMetadataSetRequest(tau_proto::AgentMetadataSet {
            agent_id: id.clone(),
            key: key.clone(),
            value: tau_proto::CborValue::Text("/refused".to_owned()),
            mutation_id: Some(tau_proto::AgentMetadataMutationId::parse("refused").expect("token")),
            inheritable: true,
        }),
    )
    .expect("request");
    h.handle_disconnect(&source);
    let successor =
        connect_ready_configured_extension(&mut h, "new-one", "one", tau_proto::ClientKind::Tool);
    reject_next_semantic_admission(&h);
    pass(&mut h);
    h.handle_publication_capacity_ready();
    assert!(successor.lock().expect("sink").iter().all(|item| !matches!(
        &item.frame,
        HarnessOutputMessage::AgentMetadataSetRejected(_)
    )));
    assert!(h.next_discovery_refresh_deadline().is_none());
    assert!(
        !h.session_runtime
            .agent_store
            .agent(&id)
            .expect("agent")
            .metadata()
            .contains_key(&key)
    );
    assert!(!h.session_runtime.agent_store.snapshot_agent_events_for_test(id.as_str()).expect("events").iter().any(|r| matches!(&r.event, Event::AgentMetadataSet(set) | Event::AgentMetadataSetRequest(set) if set.key == key)));
}

#[test]
fn deferred_install_cannot_overtake_committed_metadata() {
    for successful_scan in [false, true] {
        let tmp = TempDir::new().expect("state");
        let mut h = setup(&tmp);
        let id = load(&mut h);
        bind(&mut h, &id, &tmp);
        ready_source(&mut h, &id, "one");
        if successful_scan {
            h.prepare_user_checkpoint(&id, true);
        }
        let first = commit_cwd(&mut h, &id, "one", "first");
        if successful_scan {
            refresh_reply(
                &mut h,
                &id,
                "one",
                first,
                vec![skill(&tmp.path().join("stale.md"), "stale", None)],
            );
        }
        connect_snapshot_interceptor(&mut h, tau_proto::EventName::AGENT_METADATA_SET);
        write_metadata(&mut h, &id, "ext_one_cwd");
        assert!(h.runtime_io.publication.pending_intercept.is_some());
        if successful_scan {
            h.adopt_ready_user_checkpoints();
        } else {
            h.process_discovery_refresh_deadlines(
                h.next_discovery_refresh_deadline().expect("scan"),
            );
        }
        assert_eq!(
            h.prompt_coordination.context_discovery.pending_agents[&id].publishing_revision,
            Some(first)
        );
        assert!(!h.runtime_io.publication.deferred.is_empty());
        pass(&mut h);
        assert_eq!(installed(&h, &id), vec![0]);
        let tree = h.session_runtime.agent_store.agent(&id).expect("agent");
        assert_eq!(
            tree.initialization_context()
                .expect("baseline")
                .discovery_revision,
            0
        );
        assert_eq!(
            tree.metadata()[&tau_proto::AgentMetadataKey::new("ext_one_cwd")].value,
            tau_proto::CborValue::Text("/latest".into())
        );
        assert!(!h.agent_context_ready_for(&id));
        let latest = h.prompt_coordination.context_discovery.pending_agents[&id].revision;
        assert!(latest > first);
        refresh_reply(&mut h, &id, "one", latest, vec![]);
        assert_eq!(installed(&h, &id), vec![0, latest]);
        assert!(h.agent_context_ready_for(&id));
        let context = &h
            .prompt_coordination
            .context_discovery
            .initialized_agent_context[&id];
        assert_eq!(context.discovery_refreshes[0].refresh_id, first);
        assert!(context.discovery_refreshes[0].error.is_some());
    }
}

#[test]
fn initial_binding_waits_for_both_provider_and_latest_scan() {
    for ready_first in [false, true] {
        let tmp = TempDir::new().expect("state");
        let mut h = setup(&tmp);
        let id = load(&mut h);
        write_metadata(&mut h, &id, "ext_one_cwd");
        let malformed = |dir: &str| tau_proto::DiscoveryAgentsFile {
            scope: tau_proto::DiscoveryScope::Other,
            display_path: None,
            file_path: tmp.path().join(dir).join("AGENTS.md"),
            content: "---\nonly-roles: engineer\n---\nbody".into(),
        };
        h.apply_fixture_agent(
            &crate::test_connection_id("one"),
            tau_proto::ExtensionAgentDiscoverySnapshotDeclared {
                catalog: None,
                session_id: h.session_runtime.current_session_id.clone(),
                agent_id: id.clone(),
                agent_initialization_id: h.prompt_coordination.context_discovery.pending_agents
                    [&id]
                    .initialization_id
                    .clone(),
                workdir_binding: Some(tau_proto::DiscoveryWorkdirBinding {
                    metadata_key: tau_proto::AgentMetadataKey::new("ext_one_cwd"),
                    user_skills: vec![],
                    user_candidates: vec![],
                    retained_user_state: vec![],
                    user_agents_files: vec![],
                }),
                refresh_id: None,
                discovery_error: None,
                frontmatter_diagnostics: vec![tau_proto::DiscoveryFrontmatterDiagnostic {
                    file_path: tmp.path().join("old/SKILL.md"),
                    message: "invalid only-roles".into(),
                }],
                skills: vec![skill(&tmp.path().join("old.md"), "old", None)],
                agents_files: vec![malformed("old")],
            },
        );
        let revision = h.prompt_coordination.context_discovery.pending_agents[&id].revision;
        assert!(event_log_events(&h).iter().any(|e| matches!(e, Event::HarnessAgentDiscoveryRefreshRequested(r)
            if !r.full_refresh && r.metadata_value == Some(tau_proto::CborValue::Text("/latest".into())))));
        let reply = |h: &mut Harness| {
            refresh_reply_with_agents(
                h,
                &id,
                "one",
                revision,
                vec![skill(&tmp.path().join("new.md"), "new", None)],
                vec![malformed("new")],
            )
        };
        if ready_first {
            ready_source(&mut h, &id, "one");
        } else {
            reply(&mut h);
        }
        assert!(!h.agent_context_ready_for(&id));
        assert!(installed(&h, &id).is_empty());
        if ready_first {
            reply(&mut h);
        } else {
            ready_source(&mut h, &id, "one");
        }
        assert!(h.agent_context_ready_for(&id));
        assert_eq!(installed(&h, &id), vec![revision]);
        let frozen = &h.prompt_coordination.context_discovery.frozen_agents[&id];
        assert!(frozen.skills.contains_key("new"));
        assert!(!frozen.skills.contains_key("old"));
        let sink = connect_test_client(&mut h, "late-ui", tau_proto::ClientKind::Ui);
        h.handle_client_event(
            "late-ui",
            TestProtocolItem::Message(subscribe_history_and_live(vec![EventSelector::Exact(
                tau_proto::EventName::HARNESS_NOTICE,
            )])),
        )
        .expect("subscribe");
        drive_harness_until_history_complete(&mut h);
        let notices = sink.lock().expect("sink");
        let alerted = |path: &str| {
            notices.iter().any(|frame| matches!(
            peel_inner_event(&frame.frame),
            Some(Event::HarnessNotice(notice))
                if notice.purpose == tau_proto::NoticePurpose::Alert && notice.message.contains(path)
        ))
        };
        assert!(alerted("new/AGENTS.md"));
        assert!(!alerted("old/AGENTS.md"));
        assert!(!alerted("old/SKILL.md"));
    }
}

#[test]
fn initial_unset_and_disconnected_scan_drop_obsolete_project_and_catalog() {
    for disconnected in [false, true] {
        let tmp = TempDir::new().expect("state");
        let mut h = setup(&tmp);
        let id = load(&mut h);
        commit_cwd(&mut h, &id, "one", "superseded");
        let source = crate::test_connection_id("one");
        h.handle_extension_event_inner(
            &source,
            Event::AgentMetadataUnsetRequest(tau_proto::AgentMetadataUnset {
                agent_id: id.clone(),
                key: tau_proto::AgentMetadataKey::new("ext_one_cwd"),
            }),
        )
        .expect("unset");
        bind(&mut h, &id, &tmp);
        assert!(event_log_events(&h).iter().any(|e| matches!(e, Event::HarnessAgentDiscoveryRefreshRequested(r) if r.metadata_value.is_none())));
        if disconnected {
            h.remove_extension_context_for_connection(&source);
        } else {
            h.process_discovery_refresh_deadlines(
                h.next_discovery_refresh_deadline().expect("scan"),
            );
            assert!(!h.agent_context_ready_for(&id));
            ready_source(&mut h, &id, "one");
        }
        assert!(h.agent_context_ready_for(&id));
        let frozen = &h.prompt_coordination.context_discovery.frozen_agents[&id];
        assert!(!frozen.skills.contains_key("old"));
        assert!(!frozen.catalog_ids.contains_key(&source));
        let context = &h
            .prompt_coordination
            .context_discovery
            .initialized_agent_context[&id];
        assert!(!context.discovery_diagnostics.is_empty());
        assert_eq!(context.discovery_refreshes.len(), 2);
        assert!(
            context
                .discovery_refreshes
                .iter()
                .all(|r| r.error.is_some())
        );
    }
}

#[test]
fn unrelated_initial_metadata_does_not_trigger_or_survive_discovery() {
    let tmp = TempDir::new().expect("state");
    let mut h = setup(&tmp);
    let id = load(&mut h);
    write_metadata(&mut h, &id, "ext_one_other");
    bind(&mut h, &id, &tmp);
    ready_source(&mut h, &id, "one");
    assert_eq!(installed(&h, &id), vec![0]);
    let frozen = &h.prompt_coordination.context_discovery.frozen_agents[&id];
    assert!(frozen.skills.contains_key("old"));
    assert!(frozen.pre_binding_mutations.is_empty());
}

fn reject_install(h: &mut Harness, id: &AgentId) {
    let revision = commit_cwd(h, id, "one", "first");
    reject_next_semantic_admission(h);
    refresh_reply(h, id, "one", revision, vec![]);
    assert!(
        h.prompt_coordination.context_discovery.pending_agents[id]
            .retained_install
            .is_some()
    );
}

#[test]
fn capacity_wake_waits_for_older_metadata_and_preserves_supersession() {
    for key in ["ext_one_other", "ext_one_cwd"] {
        let tmp = TempDir::new().expect("state");
        let mut h = setup(&tmp);
        let id = load(&mut h);
        bind(&mut h, &id, &tmp);
        ready_source(&mut h, &id, "one");
        reject_install(&mut h, &id);
        connect_snapshot_interceptor(&mut h, tau_proto::EventName::AGENT_METADATA_SET);
        write_metadata(&mut h, &id, key);
        h.handle_publication_capacity_ready();
        assert_eq!(installed(&h, &id), vec![0]);
        pass(&mut h);
        if key == "ext_one_cwd" {
            assert_eq!(installed(&h, &id), vec![0]);
            assert!(!event_log_events(&h).iter().any(|e|matches!(e,Event::HarnessAgentContextInitialized(c) if c.discovery_revision == 1)));
            refresh_reply(&mut h, &id, "one", 2, vec![]);
            assert_eq!(installed(&h, &id), vec![0, 2]);
            let projection = &h
                .prompt_coordination
                .context_discovery
                .initialized_agent_context[&id];
            assert_eq!(projection.discovery_refreshes.len(), 2);
            assert!(projection.discovery_refreshes[0].error.is_some());
        } else {
            assert_eq!(installed(&h, &id), vec![0, 1]);
        }
    }
}

#[test]
fn repeated_rejection_needs_a_new_capacity_transition() {
    let tmp = TempDir::new().expect("state");
    let mut h = setup(&tmp);
    let id = load(&mut h);
    bind(&mut h, &id, &tmp);
    ready_source(&mut h, &id, "one");
    reject_install(&mut h, &id);
    reject_next_semantic_admission(&h);
    h.handle_publication_capacity_ready();
    connect_snapshot_interceptor(&mut h, tau_proto::EventName::AGENT_METADATA_SET);
    write_metadata(&mut h, &id, "ext_one_other");
    pass(&mut h);
    assert_eq!(installed(&h, &id), vec![0]);
    h.handle_publication_capacity_ready();
    assert_eq!(installed(&h, &id), vec![0, 1]);
}

#[test]
fn parked_projection_preserves_other_agents_capacity_wake() {
    let tmp = TempDir::new().expect("state");
    let mut h = setup(&tmp);
    let ids = [load(&mut h), load(&mut h)];
    for id in &ids {
        bind(&mut h, id, &tmp);
        ready_source(&mut h, id, "one");
        reject_install(&mut h, id);
    }
    connect_snapshot_interceptor(
        &mut h,
        tau_proto::EventName::HARNESS_AGENT_CONTEXT_INITIALIZED,
    );
    h.handle_publication_capacity_ready();
    assert_eq!(
        ids.iter()
            .filter(|id| installed(&h, id) == vec![0, 1])
            .count(),
        1
    );
    pass(&mut h);
    pass(&mut h);
    for id in &ids {
        assert_eq!(installed(&h, id), vec![0, 1]);
    }
}

#[test]
fn only_hard_failure_withdraws_the_affected_sources_catalog() {
    for hard in [false, true] {
        let tmp = TempDir::new().expect("state");
        let mut h = quiet_provider_harness(tmp.path()).expect("harness");
        let sink =
            connect_ready_configured_extension(&mut h, "one", "one", tau_proto::ClientKind::Tool);
        connect_ready_configured_extension(&mut h, "two", "two", tau_proto::ClientKind::Tool);
        for name in ["one", "two"] {
            register_discovery_test_provider(&mut h, name);
        }
        let id = load(&mut h);
        bind(&mut h, &id, &tmp);
        ready_source(&mut h, &id, "one");
        initialize_source(
            &mut h,
            &id,
            "two",
            skill(&tmp.path().join("user.md"), "user", None),
            skill(&tmp.path().join("other.md"), "other", None),
        );
        let source = crate::test_connection_id("one");
        let other = crate::test_connection_id("two");
        let frozen = h
            .prompt_coordination
            .context_discovery
            .frozen_agents
            .get_mut(&id)
            .expect("loaded");
        let other_catalog = frozen.catalog_ids[&other];
        frozen
            .workdir_sources
            .get_mut(&source)
            .expect("source")
            .next_scan = Instant::now();
        if hard {
            h.prepare_user_checkpoint(&id, true);
            let rev = commit_cwd(&mut h, &id, "one", "first");
            refresh_reply(
                &mut h,
                &id,
                "one",
                rev,
                vec![skill(&tmp.path().join("stage.md"), "stage", None)],
            );
        } else {
            assert!(h.refresh_discovery_if_due(&id));
        }
        let catalog =
            h.prompt_coordination.context_discovery.pending_agents[&id].catalog_ids[&source];
        sink.lock().expect("sink").clear();
        if hard {
            commit_cwd(&mut h, &id, "one", "later");
            h.adopt_ready_user_checkpoints();
        }
        h.process_discovery_refresh_deadlines(h.next_discovery_refresh_deadline().expect("scan"));
        let frozen = &h.prompt_coordination.context_discovery.frozen_agents[&id];
        assert_eq!(frozen.catalog_ids[&other], other_catalog);
        assert_eq!(frozen.catalog_ids.get(&source), (!hard).then_some(&catalog));
        assert_eq!(frozen.skills.contains_key("old"), !hard);
        assert_eq!(sink.lock().expect("sink").iter().any(|frame|matches!(frame.frame,HarnessOutputMessage::SkillCatalogAccepted(id) if id == catalog)), !hard);
    }
}

#[test]
fn restored_skill_command_waits_for_the_new_project() {
    let tmp = TempDir::new().expect("state");
    let mut h = echo_harness(tmp.path()).expect("harness");
    let agent = load(&mut h);
    h.shutdown().expect("shutdown");
    drop(h);
    let mut h = resume_with_source(tmp.path(), |_| {});
    write_metadata(&mut h, &agent, "ext_one_cwd");
    bind(&mut h, &agent, &tmp);
    ready_source(&mut h, &agent, "one");
    h.handle_authenticated_ui_prompt_submitted(
        crate::harness::harness_connection_id(),
        tau_proto::UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: h.session_runtime.current_session_id.clone(),
            text: ":skill new arguments".to_owned(),
            agent_id: agent.clone(),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
    )
    .expect("queue skill");
    assert_eq!(prompt_created_count(&h), 0);

    let revision = h.prompt_coordination.context_discovery.pending_agents[&agent].revision;
    refresh_reply(
        &mut h,
        &agent,
        "one",
        revision,
        vec![skill(&tmp.path().join("new.md"), "new", None)],
    );
    let prompt = read_nth_prompt_created(&h, 0);
    let context = serde_json::to_string(&prompt.context).expect("context");
    assert!(context.contains("body new"));
    assert!(!context.contains("old project instructions"));
    assert!(!context.contains(":skill new"));
    h.shutdown().expect("shutdown");
}
