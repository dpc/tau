//! Canonical discovery delivery without independent model activation.

use super::workdir_refresh::{
    commit_cwd, commit_cwd_at, initialize_source, refresh_reply, refresh_reply_with_agents,
};
use super::*;
use crate::harness::tests::dispatch::{
    enable_remote_compaction_for_test_model, final_tool_result, provider_tool_response,
    shared_test_tool_spec,
};
use crate::harness::tests::lifecycle::connect_socket_ui;

/// Initial discovery remains passive until an ordinary turn, appears only in
/// chronological classified context, never the global instruction prefix.
#[test]
fn discovery_initial_delivery_is_lazy_and_preserves_source_authority() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    h.apply_fixture_session(
        &crate::test_connection_id("discovery"),
        snapshot(
            vec![skill(
                &tmp.path().join("skill.md"),
                "lazy-catalog-sentinel",
                None,
            )],
            vec![tau_proto::DiscoveryAgentsFile {
                scope: tau_proto::DiscoveryScope::Other,
                file_path: tmp.path().join("AGENTS.md"),
                display_path: None,
                content: "lazy-agents-sentinel </agents_md>".to_owned(),
            }],
        ),
    );
    let cid = ensure_test_user_agent(&mut h);
    assert_eq!(prompt_created_count(&h), 0);
    assert!(!event_log_events(&h).iter().any(|event| matches!(
        event, Event::AgentUserMessageInjected(injected) if injected.discovery_context.is_some()
    )));
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("first".to_owned()))
        .expect("first turn");
    assert_eq!(prompt_created_count(&h), 1);
    let first = read_nth_prompt_created(&h, 0);
    assert!(!first.system_prompt.contains("lazy-catalog-sentinel"));
    assert!(!first.system_prompt.contains("lazy-agents-sentinel"));
    let deliveries = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentUserMessageInjected(injected) if injected.discovery_context.is_some() => {
                Some(injected)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(deliveries.len(), 1);
    assert!(!deliveries[0].inference_activation);
    let rendered = deliveries[0]
        .discovery_context
        .as_ref()
        .expect("delivery")
        .render();
    assert!(deliveries[0].text.is_empty());
    let envelopes = deliveries[0]
        .discovery_context
        .as_ref()
        .expect("initial discovery")
        .classified_envelopes();
    assert_eq!(envelopes.len(), 3);
    assert_eq!(envelopes[0].0, tau_proto::ContextAuthority::System);
    assert_eq!(envelopes[1].0, tau_proto::ContextAuthority::ToolData);
    assert_eq!(envelopes[2].0, tau_proto::ContextAuthority::ToolData);
    assert!(tau_proto::SKILLS_PAYLOAD_ENVELOPE.matches_whole(&envelopes[0].1));
    assert!(tau_proto::SKILLS_PAYLOAD_ENVELOPE.matches_whole(&envelopes[1].1));
    assert!(tau_proto::AGENTS_MD_PAYLOAD_ENVELOPE.matches_whole(&envelopes[2].1));
    assert!(rendered.contains("lazy-agents-sentinel &lt;/agents_md&gt;"));
    for (authority, text) in &envelopes {
        assert!(
        first.context.flatten().iter().any(|item| matches!(item,
            tau_proto::ContextItem::Message(message)
                if message.role == (*authority).into() && matches!(message.content.as_slice(),
                    [tau_proto::ContentPart::Text { text: candidate }] if without_context_time(candidate) == text.as_str())
        )),
        "each discovery envelope has its own generic text carrier"
      );
    }
    assert!(
        serde_json::to_string(&first.context)
            .expect("context")
            .contains("lazy-catalog-sentinel")
    );
    assert!(h.discovery_context_delta(&cid).is_none());
    h.handle_provider_response_finished(provider_text_response(
        &first.agent_prompt_id,
        first.agent_id.clone(),
        "done",
    ))
    .expect("finish");
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("second".to_owned()))
        .expect("second turn");
    assert_eq!(prompt_created_count(&h), 2);
    let second = read_nth_prompt_created(&h, 1);
    let text = serde_json::to_string(&second.context).expect("context");
    assert_eq!(text.matches("<skills ").count(), 2);
    assert_eq!(text.matches("<agents_md ").count(), 1);
    h.shutdown().expect("shutdown");
}

/// Instruction refreshes use the same cumulative receipts as advertisements:
/// removals and unchanged returns are silent, edits and reversions use the
/// shorter representation, and repeated visits never create scope-only
/// messages.
#[test]
fn discovery_instruction_refreshes_deliver_only_new_or_latest_changed_files() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(&mut h, "one", "one", tau_proto::ClientKind::Tool);
    register_discovery_test_provider(&mut h, "one");
    let role = h.config.selected_role.clone();
    let cid = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let user = skill(&tmp.path().join("user.md"), "user", None);
    let project = skill(&tmp.path().join("project.md"), "project", None);
    initialize_source(&mut h, &agent, "one", user.clone(), project.clone());
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("initial".to_owned()))
        .expect("initial");
    let mut prompt = read_nth_prompt_created(&h, 0);
    let original = tau_proto::DiscoveryAgentsFile {
        scope: tau_proto::DiscoveryScope::Other,
        display_path: None,
        file_path: tmp.path().join("AGENTS.project.md"),
        content: "old project instructions one".to_owned(),
    };
    let new = tau_proto::DiscoveryAgentsFile {
        scope: tau_proto::DiscoveryScope::Other,
        display_path: None,
        file_path: tmp.path().join("other/AGENTS.md"),
        content: "new instructions".to_owned(),
    };
    let mut edited = original.clone();
    edited.content = "replacement instructions </agents_md>".to_owned();
    let mut long = original.clone();
    long.content = format!(
        "{}Old rule.\nFollow the other rules.",
        "Common guidance.\n".repeat(20)
    );
    let mut sparse_edit = long.clone();
    sparse_edit.content = sparse_edit.content.replace("Old rule.", "New rule.");
    let mut later_edit = sparse_edit.clone();
    later_edit.content = later_edit.content.replace("New rule.", "Revised rule.");
    let mut count = 1;
    for (index, files) in [
        vec![],
        vec![new],
        vec![original.clone()],
        vec![edited],
        vec![original.clone()],
        vec![original],
        vec![long],
        vec![sparse_edit],
        vec![later_edit.clone()],
        vec![later_edit],
    ]
    .into_iter()
    .enumerate()
    {
        h.handle_provider_response_finished(provider_text_response(
            &prompt.agent_prompt_id,
            prompt.agent_id.clone(),
            "done",
        ))
        .expect("finish");
        let revision = commit_cwd(&mut h, &agent, "one", &format!("instructions-{index}"));
        refresh_reply_with_agents(
            &mut h,
            &agent,
            "one",
            revision,
            vec![user.clone(), project.clone()],
            files,
        );
        let needs_delivery = matches!(index, 1 | 3 | 4 | 6..=8);
        assert_eq!(h.discovery_context_delta(&cid).is_some(), needs_delivery);
        assert_eq!(
            prompt_created_count(&h),
            (index + 1) as u64,
            "refresh stays passive"
        );
        h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("next".to_owned()))
            .expect("next");
        prompt = read_nth_prompt_created(&h, index + 1);
        let deliveries = event_log_events(&h)
            .into_iter()
            .filter_map(|event| match event {
                Event::AgentUserMessageInjected(injected) => injected.discovery_context,
                _ => None,
            })
            .collect::<Vec<_>>();
        count += usize::from(needs_delivery);
        assert_eq!(deliveries.len(), count);
        if needs_delivery {
            let delivery = deliveries.last().expect("delivery");
            assert_eq!(delivery.items.len(), 1);
            assert_eq!(delivery.updated.is_empty(), index == 1);
            let text = delivery.render();
            assert!(!text.contains("<skills>"));
            assert_eq!(text.matches("<agents_md ").count(), 1);
            if index == 3 {
                assert!(text.contains("updated=\"true\""));
                assert!(text.contains("replacement instructions &lt;/agents_md&gt;"));
                assert!(!text.contains("format=\"diff\""));
            } else if index == 4 {
                assert!(text.contains("updated=\"true\""));
                assert!(text.contains("old project instructions one"));
                assert!(!text.contains("format=\"diff\""));
            } else if index == 6 {
                assert!(text.contains(&"Common guidance.\n".repeat(20)));
                assert!(!text.contains("format=\"diff\""));
            } else if matches!(index, 7 | 8) {
                assert!(text.contains("updated=\"true\" format=\"diff\""));
                assert!(
                    text.contains(if index == 7 {
                        "-Old rule.\n+New rule."
                    } else {
                        "-New rule.\n+Revised rule."
                    }),
                    "{text}"
                );
                assert!(!text.contains(&"Common guidance.\n".repeat(2)));
            }
        }
        assert!(h.discovery_context_delta(&cid).is_none());
    }
    h.shutdown().expect("shutdown");
}

#[test]
fn discovery_instruction_updates_follow_selected_branch_after_cold_resume() {
    // Start at the finalized discovery boundary. The scanner need not run
    // for the selected branch to have a different receipt from another one.
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let cid = ensure_test_user_agent(&mut h);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let file =
        |name: &str, rule: &str, applies_to: Option<&str>| crate::discovery::DiscoveredAgentsFile {
            applies_to: applies_to.map(Into::into),
            scope: tau_proto::DiscoveryScope::User,
            source_id: crate::harness::harness_connection_id().clone(),
            file_path: tmp.path().join(name),
            display_path: None,
            content: format!("{}{rule}\n", "Common guidance.\n".repeat(20)),
        };
    let v1 = file("AGENTS.md", "First rule.", None);
    let v2 = file("AGENTS.md", "Second rule.", None);
    let v3 = file("AGENTS.md", "Third rule.", None);
    let old_scope = file("AGENTS.scoped.md", "Scoped rule.", Some("/old"));
    let new_scope = file("AGENTS.scoped.md", "Scoped rule.", Some("/new"));
    let publish_snapshot = |h: &mut Harness, cid: &AgentId, files: &[_]| {
        set_test_agent_context_wait(h, agent.clone(), Default::default());
        h.publish_for_agent(
            cid,
            Event::AgentInitializationContextSet(tau_proto::AgentInitializationContextSet {
                discovery_items: crate::prompt::discovery_context_items(&[], files),
                discovery_revision: 0,
                discovery_refreshes: Vec::new(),
                discovery_diagnostics: Vec::new(),
                session_id: h.session_runtime.current_session_id.clone(),
                agent_id: agent.clone(),
                agent_initialization_id: tau_proto::AgentInitializationId::parse("test-init")
                    .expect("initialization id"),
                agents_message: None,
                effective_skills: Vec::new(),
                agents_files: Vec::new(),
            }),
        );
    };
    let turn = |h: &mut Harness, cid: &AgentId| {
        let index = prompt_created_count(h) as usize;
        h.dispatch_prompt_for_agent(cid, PendingPrompt::user("continue".to_owned()))
            .expect("dispatch");
        let prompt = read_nth_prompt_created(h, index);
        h.handle_provider_response_finished(provider_text_response(
            &prompt.agent_prompt_id,
            prompt.agent_id,
            "done",
        ))
        .expect("finish");
    };
    let initial = crate::prompt::discovery_context_items(&[], std::slice::from_ref(&v1));
    let identity = &initial[0].identity;
    let assert_diff = |delivery: &tau_proto::DiscoveryContextDelivery, new_rule: &str| {
        assert_eq!(
            delivery.instruction_diffs.as_ref().expect("diffs")[identity].base_version,
            initial[0].version
        );
        let text = delivery.render();
        assert!(text.contains("updated=\"true\" format=\"diff\""), "{text}");
        assert!(
            text.contains(&format!("-First rule.\n+{new_rule}")),
            "{text}"
        );
    };
    let latest_delivery = |h: &Harness| {
        event_log_events(h)
            .into_iter()
            .rev()
            .find_map(|event| match event {
                Event::AgentUserMessageInjected(injected) => injected.discovery_context,
                _ => None,
            })
            .expect("discovery delivery")
    };

    publish_snapshot(&mut h, &cid, &[v1.clone(), old_scope]);
    turn(&mut h, &cid);
    let earlier = h.agent_runtime.agent_registry.agents[&cid]
        .identity
        .head
        .expect("first completed node");
    publish_snapshot(&mut h, &cid, &[v2.clone(), new_scope.clone()]);
    turn(&mut h, &cid);
    assert_diff(&latest_delivery(&h), "Second rule.");

    let (ui_id, _ui) = connect_socket_ui(&mut h);
    h.handle_ui_navigate_tree(
        &ui_id,
        tau_proto::UiNavigateTree {
            session_id: h.session_runtime.current_session_id.clone(),
            target_agent_id: Some(agent.clone()),
            target: tau_proto::UiTreeNavigationTarget::Node(earlier),
        },
    )
    .expect("rewind to the first completed node");

    let expected_update = |h: &mut Harness, cid: &AgentId| {
        assert_eq!(
            h.agent_runtime.agent_registry.agents[cid].identity.head,
            Some(earlier)
        );
        publish_snapshot(h, cid, std::slice::from_ref(&v1));
        assert!(h.discovery_context_delta(cid).is_none(), "already visible");

        publish_snapshot(h, cid, std::slice::from_ref(&v3));
        let revised = h.discovery_context_delta(cid).expect("new instruction");
        assert_diff(&revised, "Third rule.");

        publish_snapshot(h, cid, &[v2.clone(), new_scope.clone()]);
        let update = h.discovery_context_delta(cid).expect("branch update");
        assert_diff(&update, "Second rule.");
        let scoped = update
            .items
            .iter()
            .find(|item| item.applies_to.as_deref() == Some("/new"))
            .expect("changed instruction scope");
        assert!(update.updated.contains(&scoped.identity));
        assert!(
            !update
                .instruction_diffs
                .as_ref()
                .expect("diffs")
                .contains_key(&scoped.identity)
        );
        assert!(
            update
                .render()
                .contains("<agents_md applies_to=\"/new\" updated=\"true\">\nCommon guidance.")
        );
        update
    };
    let live = expected_update(&mut h, &cid);
    h.shutdown().expect("shutdown");
    drop(h);

    let mut h =
        quiet_provider_harness_with_start_reason(tmp.path(), tau_proto::SessionStartReason::Resume)
            .expect("cold resume");
    let cid = h
        .runtime_agent_id_for_target_agent(Some(agent.as_str()))
        .expect("restored route");
    assert_eq!(expected_update(&mut h, &cid), live);
    turn(&mut h, &cid);
    assert_eq!(latest_delivery(&h), live);
    assert!(h.discovery_context_delta(&cid).is_none());
    h.shutdown().expect("shutdown");
}

/// A source refresh follows the closed tool round as user input in the same
/// continuation; unchanged items are omitted cumulatively, while edits and
/// reversions replace the latest delivered content with short identity notices.
#[test]
fn discovery_workdir_terminal_preserves_turn_and_reuses_surviving_versions() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(&mut h, "one", "one", tau_proto::ClientKind::Tool);
    register_discovery_test_provider(&mut h, "one");
    let mut setter = shared_test_tool_spec("workdir");
    setter.tags.push(tau_proto::ToolTag::new("shell:workdir"));
    h.tool_routing
        .registry
        .register(&crate::test_connection_id("one"), setter);
    h.tool_routing.registry.register(
        &crate::test_connection_id("one"),
        shared_test_tool_spec("other"),
    );
    let role = h.config.selected_role.clone();
    let cid = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    let user = skill(&tmp.path().join("user.md"), "user", None);
    let old = skill(&tmp.path().join("old.md"), "old", None);
    let new = skill(&tmp.path().join("new.md"), "new", None);
    let mut edited = old.clone();
    edited.description = "edited advertisement at the same identity".to_owned();
    initialize_source(&mut h, &agent, "one", user.clone(), old.clone());
    // Simulate the scanner consuming the path from the correlated refresh,
    // rather than independently giving it the setter's requested path.
    let commit_and_declare_workdir = |h: &mut Harness, mutation: &str, path: &str| {
        let revision = commit_cwd_at(h, &agent, "one", mutation, path);
        let committed_path = event_log_events(h)
            .into_iter()
            .find_map(|event| match event {
                Event::HarnessAgentDiscoveryRefreshRequested(request)
                    if request.agent_id == agent && request.refresh_id == revision =>
                {
                    Some(request.metadata_value)
                }
                _ => None,
            })
            .expect("correlated discovery refresh request");
        let Some(CborValue::Text(committed_path)) = committed_path else {
            panic!("expected a committed directory path, got {committed_path:?}");
        };
        assert_eq!(committed_path, path);
        h.prompt_coordination
            .context_discovery
            .agent_context
            .publish(
                agent.clone(),
                tau_proto::AgentContextKey::new("workdir"),
                crate::test_connection_id("one"),
                "one".into(),
                tau_proto::AgentContextValue(
                    serde_json::json!({"path": committed_path, "status": "available"}),
                ),
            );
        revision
    };
    let revision = commit_and_declare_workdir(&mut h, "initial-workdir", "/project-a");
    refresh_reply_with_agents(
        &mut h,
        &agent,
        "one",
        revision,
        vec![user.clone(), old.clone()],
        vec![tau_proto::DiscoveryAgentsFile {
            scope: tau_proto::DiscoveryScope::Other,
            display_path: None,
            file_path: old.file_path.with_file_name("AGENTS.project.md"),
            content: "old project instructions one".to_owned(),
        }],
    );
    h.dispatch_prompt_for_agent(&cid, PendingPrompt::user("move directories".to_owned()))
        .expect("initial");
    let mut prompt = read_nth_prompt_created(&h, 0);
    let initial = prompt.context.flatten_iter().collect::<Vec<_>>();
    let discovery = initial
        .iter()
        .filter_map(|item| match item {
            tau_proto::ContextItem::Message(message) => match message.content.as_slice() {
                [tau_proto::ContentPart::Text { text }] => {
                    Some((message.role.clone(), text.as_str()))
                }
                _ => None,
            },
            _ => None,
        })
        .filter_map(|(role, text)| {
            ["<skills", "<workdir", "<agents_md"]
                .into_iter()
                .find(|tag| text.starts_with(tag))
                .map(|tag| (role, tag, text))
        })
        .collect::<Vec<_>>();
    use tau_proto::ContextRole::{System, ToolData};
    assert!(
        matches!(
            discovery.as_slice(),
            [(System, "<skills", _), (ToolData, "<workdir", workdir), (_, "<skills", _), ..]
                if workdir.ends_with(">\n/project-a\n</workdir>")
        ),
        "initial workdir follows built-in skills and precedes file discovery: {discovery:?}"
    );
    assert!(discovery.iter().any(|(_, tag, _)| *tag == "<agents_md"));
    let system_prompt = prompt.system_prompt.clone();
    assert!(!system_prompt.contains("/project-a"));
    for (_, _, text) in &discovery {
        assert!(!system_prompt.contains(without_context_time(text).as_ref()));
    }
    // A preference change during the tool round must not replace the model
    // that owns its continuation or hide that owner's visible shell state.
    let other = tau_proto::ModelId::from("test/no-tools");
    let mut info = h.provider_runtime.model_info[&prompt.model].clone();
    info.id = other.clone();
    info.supported_tool_types.clear();
    h.provider_runtime.model_info.insert(other.clone(), info);
    let route = h.provider_runtime.model_routes[&prompt.model].clone();
    h.provider_runtime.model_routes.insert(other.clone(), route);
    h.agent_runtime
        .agent_registry
        .agents
        .get_mut(&cid)
        .expect("agent")
        .identity
        .model_override = Some(other);
    for (index, project) in [new, old.clone(), old.clone(), edited, old.clone(), old]
        .into_iter()
        .enumerate()
    {
        let call_id = format!("workdir-{index}");
        let sibling_id = format!("other-{index}");
        let mut response =
            provider_tool_response(&prompt, &call_id, "workdir", CborValue::Map(Vec::new()));
        response.output_items.extend(
            provider_tool_response(&prompt, &sibling_id, "other", CborValue::Map(Vec::new()))
                .output_items,
        );
        h.handle_provider_response_finished(response)
            .expect("parallel tool round");
        let path = if index == 0 {
            "/project-b"
        } else {
            "/project-a"
        };
        let revision = commit_and_declare_workdir(&mut h, &call_id, path);
        refresh_reply(&mut h, &agent, "one", revision, vec![user.clone(), project]);
        assert_eq!(
            prompt_created_count(&h),
            u64::try_from(index + 1).expect("count"),
            "refresh must not call a provider"
        );
        let result = final_tool_result(&call_id, "workdir", "cwd committed");
        h.handle_extension_event(
            "one",
            TestProtocolItem::Event(Event::ToolResultReported(result)),
        )
        .expect("workdir terminal");
        assert_eq!(
            prompt_created_count(&h),
            u64::try_from(index + 1).expect("count"),
            "discovery must wait for the complete tool round"
        );
        h.handle_extension_event(
            "one",
            TestProtocolItem::Event(Event::ToolResultReported(final_tool_result(
                &sibling_id,
                "other",
                "other completed",
            ))),
        )
        .expect("sibling terminal");
        assert_eq!(
            prompt_created_count(&h),
            u64::try_from(index + 2).expect("count")
        );
        prompt = read_nth_prompt_created(&h, index + 1);
        assert_eq!(prompt.system_prompt, system_prompt);
        assert!(
            prompt.context.flatten().starts_with(&initial),
            "continuations keep the initial transcript prefix intact"
        );
        let terminal = event_log_events(&h)
            .into_iter()
            .find_map(|event| match event {
                Event::ProviderToolResult(result) if result.call_id.as_str() == call_id => {
                    Some(result)
                }
                _ => None,
            })
            .expect("canonical result");
        assert_eq!(
            terminal.presentation,
            tau_proto::ToolResultPresentation::ToolPayload
        );
        assert_eq!(terminal.result, CborValue::Text("cwd committed".to_owned()));
        let deliveries = event_log_events(&h)
            .into_iter()
            .filter_map(|event| match event {
                Event::AgentUserMessageInjected(injected) => injected.discovery_context,
                _ => None,
            })
            .collect::<Vec<_>>();
        let delivery = deliveries.last().expect("discovery delivery");
        match index {
            0 => {
                assert_eq!(deliveries.len(), 2);
                assert_eq!(delivery.items.len(), 1);
                assert_eq!(delivery.items[0].identity, "skill:new");
            }
            1 | 2 => {
                assert_eq!(deliveries.len(), 3);
                assert!(
                    delivery.items.is_empty(),
                    "a return without catalog edits sends only the cwd"
                );
            }
            3 => {
                assert_eq!(deliveries.len(), 4);
                assert_eq!(delivery.items.len(), 1);
                assert_eq!(delivery.items[0].identity, "skill:old");
                assert!(delivery.items[0].content.is_empty());
                assert_eq!(delivery.updated, vec!["skill:old"]);
                assert!(
                    delivery
                        .render()
                        .contains("<skills updated=\"true\">\n* `old`\n</skills>")
                );
            }
            4 => {
                assert_eq!(deliveries.len(), 5);
                assert_eq!(
                    delivery.items.len(),
                    1,
                    "reversion replaces the last delivered edit"
                );
                assert_eq!(delivery.updated, vec!["skill:old"]);
                assert!(!delivery.render().contains("edited advertisement"));
            }
            5 => assert_eq!(deliveries.len(), 5),
            other => panic!("unexpected discovery delivery: {other:?}"),
        }
        let paths = deliveries
            .iter()
            .flat_map(|d| &d.workdirs)
            .map(|w| w.path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            paths,
            &["/project-a", "/project-b", "/project-a"][..if index == 0 { 2 } else { 3 }]
        );
        if matches!(index, 0 | 1 | 3 | 4) {
            let blocks = &prompt.context.blocks;
            assert!(matches!(
                blocks.last(),
                Some(tau_proto::ContextBlock::UserInput(_))
            ));
            assert!(matches!(
                blocks.get(blocks.len() - 2),
                Some(tau_proto::ContextBlock::ToolResults(_))
            ));
        }
        assert!(
            delivery
                .scope
                .iter()
                .any(|item| item.identity == "skill:user")
        );
        assert!(
            delivery
                .items
                .iter()
                .all(|item| item.identity != "skill:user")
        );
        assert!(h.discovery_context_delta(&cid).is_none());
    }
    let events = event_log_events(&h);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::AgentOuterTurnStarted(_)))
            .count(),
        1
    );
    assert_eq!(events.iter().filter(|event| matches!(
        event, Event::AgentUserMessageInjected(injected) if injected.discovery_context.is_some()
    )).count(), 5);
    h.shutdown().expect("shutdown");
}

/// A passive delivery can overtake the committed inline trigger before
/// checkpointing. The control item still terminates the materialized prompt.
#[test]
fn discovery_overtaking_inline_trigger_precedes_its_control_item() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    enable_remote_compaction_for_test_model(&mut h);
    h.apply_fixture_session(
        &crate::test_connection_id("discovery"),
        snapshot(
            vec![skill(
                &tmp.path().join("skill.md"),
                "inline-discovery",
                None,
            )],
            vec![],
        ),
    );
    let cid = ensure_test_user_agent(&mut h);
    let id = durable_agent_id_for_conversation(&h, &cid);
    h.handle_compact_request(
        crate::harness::harness_connection_id(),
        h.session_runtime.current_session_id.clone(),
        Some(id.as_str()),
    );
    let events = event_log_events(&h);
    let trigger = events
        .iter()
        .position(|e| matches!(e, Event::AgentCompactionTriggered(_)))
        .expect("trigger");
    let delivery = events
        .iter()
        .position(
            |e| matches!(e, Event::AgentUserMessageInjected(i) if i.discovery_context.is_some()),
        )
        .expect("discovery");
    assert!(trigger < delivery);
    let prompt = read_nth_prompt_created(&h, 0);
    assert!(
        serde_json::to_string(&prompt.context)
            .expect("context")
            .contains("inline-discovery")
    );
    let items = prompt.context.flatten();
    assert_eq!(items.last(), Some(&ContextItem::CompactionTrigger));
    assert_eq!(
        items
            .iter()
            .filter(|i| matches!(i, ContextItem::CompactionTrigger))
            .count(),
        1
    );
    h.shutdown().expect("shutdown");
}
