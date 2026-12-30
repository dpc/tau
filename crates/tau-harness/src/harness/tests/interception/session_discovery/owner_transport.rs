//! Real SDK producer with deliberately different file and reference namespaces.

use std::os::unix::net::UnixStream;
use std::sync::mpsc;

use tau_proto::{HarnessInputReader, HarnessOutputWriter};
use tau_skills::owned_catalog::OwnedCatalog;

use super::*;
use crate::harness::tool_runtime::ExecChildOwner;

struct GuideProducer;

#[test]
fn nested_skill_read_settles_once_after_owner_or_agent_changes()
-> Result<(), Box<dyn std::error::Error>> {
    for change in ["refresh", "disconnect", "unload"] {
        let tmp = TempDir::new()?;
        let mut h = quiet_provider_harness(tmp.path())?;
        let source = crate::test_connection_id("guide-owner");
        connect_ready_configured_extension(
            &mut h,
            source.as_str(),
            "packaged",
            tau_proto::ClientKind::Tool,
        );
        let candidate = skill(&tmp.path().join("guide.md"), "guide", None);
        h.apply_fixture_session(&source, snapshot(vec![candidate], vec![]));
        let cid = h.create_durable_user_agent(
            h.session_runtime.current_session_id.clone(),
            &h.config.selected_role.clone(),
        );
        let agent = durable_agent_id_for_conversation(&h, &cid);
        h.ensure_loaded_agent_for_agent(&cid, &agent);
        let call: ToolCallId = "exec-guide".into();
        let runtime = &mut h.tool_routing.tool_runtime;
        runtime.exec_inner_calls.insert(
            call.clone(),
            ExecChildOwner {
                prompt: tau_proto::AgentPromptId::parse("skill-outer")?,
                parent_call_id: "outer".into(),
                media_source_key: None,
            },
        );
        runtime
            .peer_internal_tool_agents
            .insert(call.clone(), cid.clone());
        runtime.pending_tools.insert(
            call.clone(),
            PendingTool {
                cancellable: true,
                name: ToolName::new("skill"),
                internal_name: ToolName::new("skill"),
                tool_type: tau_proto::ToolType::Function,
                provider_media: None,
                image_storage: Default::default(),
            },
        );
        h.bump_tools_started_for(&cid);
        let mut host = InternalToolHost::new(&mut h);
        let guide = host
            .discovered_skills(&cid)
            .into_iter()
            .find(|s| s.name == "guide")
            .expect("guide");
        let (tx, rx) = mpsc::channel();
        let owner = cid.clone();
        let child = call.clone();
        host.read_owner_skill(cid.clone(), call.clone(), &guide, move |host, result| {
            let error = result.expect_err("stale guide must not load");
            tx.send(error.clone()).expect("record completion");
            host.finish_tool_with_display_error(
                &owner,
                child,
                ToolName::new("skill"),
                tau_proto::ToolType::Function,
                error,
                None,
                None,
            );
        });
        assert!(rx.try_recv().is_err());
        match change {
            "refresh" => {
                h.prompt_coordination
                    .context_discovery
                    .frozen_agents
                    .get_mut(&agent)
                    .expect("installed agent discovery")
                    .revision += 1
            }
            "disconnect" => h.handle_disconnect(&source),
            _ => h.remove_agent_expected(&cid),
        }
        skill_fixture::serve(&mut h);
        let error = rx.try_recv().expect("child settled");
        assert!(
            error.contains(if change == "disconnect" {
                "unavailable"
            } else {
                "selection changed"
            }),
            "{change}: {error}"
        );
        assert!(
            !h.tool_routing
                .tool_runtime
                .exec_inner_calls
                .contains_key(&call)
        );
        assert!(!h.is_running_tool_call(&call));
    }
    Ok(())
}

#[test]
fn replacement_packaged_skill_requires_new_owner_bytes_and_install()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let mut h = quiet_provider_harness(tmp.path())?;
    let original = crate::test_connection_id("first-owner");
    let replacement = crate::test_connection_id("second-owner");
    connect_ready_configured_extension(
        &mut h,
        original.as_str(),
        "packaged",
        tau_proto::ClientKind::Tool,
    );
    let mut candidate = skill(&tmp.path().join("guide.md"), "guide", None);
    h.apply_fixture_session(&original, snapshot(vec![candidate.clone()], vec![]));
    let role = h.config.selected_role.clone();
    let cid = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    let agent = durable_agent_id_for_conversation(&h, &cid);
    h.ensure_loaded_agent_for_agent(&cid, &agent);
    let before = h
        .user_skill_address(&agent, ":skill guide")
        .expect("old address");
    register_discovery_test_provider(&mut h, original.as_str());
    let second = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    let custom = durable_agent_id_for_conversation(&h, &second);
    let file = |content: &str| tau_proto::DiscoveryAgentsFile {
        scope: tau_proto::DiscoveryScope::Other,
        display_path: None,
        file_path: tmp.path().join("AGENTS.md"),
        content: content.to_string(),
    };
    h.apply_fixture_agent(
        &original,
        tau_proto::ExtensionAgentDiscoverySnapshotDeclared {
            catalog: None,
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: custom.clone(),
            agent_initialization_id: h.prompt_coordination.context_discovery.pending_agents
                [&custom]
                .initialization_id
                .clone(),
            workdir_binding: None,
            refresh_id: None,
            discovery_error: None,
            frontmatter_diagnostics: vec![],
            skills: vec![skill(&tmp.path().join("custom.md"), "custom", None)],
            agents_files: vec![file("Agent override")],
        },
    );
    workdir_refresh::ready_source(&mut h, &custom, original.as_str());
    let custom_address = h
        .user_skill_address(&custom, ":skill custom")
        .expect("agent guide");
    h.handle_disconnect(&original);
    h.rebind_workdir_discovery_source(&original, &replacement);
    assert_eq!(
        h.user_skill_address(&agent, ":skill guide"),
        Some(before.clone()),
        "rebind cannot transfer old capabilities"
    );
    connect_ready_configured_extension(
        &mut h,
        replacement.as_str(),
        "packaged",
        tau_proto::ClientKind::Tool,
    );
    std::fs::write(&candidate.file_path, "replacement guide body")?;
    candidate.description = "replacement metadata".into();
    h.apply_fixture_session(
        &replacement,
        snapshot(vec![candidate], vec![file("Session replacement")]),
    );
    assert_eq!(
        h.user_skill_address(&custom, ":skill custom"),
        Some(custom_address)
    );
    assert!(h.user_skill_address(&custom, ":skill guide").is_none());
    let custom_delta = h
        .discovery_context_delta(&second)
        .expect("custom discovery")
        .render();
    assert!(custom_delta.contains("Agent override"));
    assert!(!custom_delta.contains("Session replacement"));
    assert!(
        h.discovery_context_delta(&cid)
            .expect("inherited discovery")
            .render()
            .contains("Session replacement")
    );
    let after = h
        .user_skill_address(&agent, ":skill guide")
        .expect("fresh address");
    assert_eq!(after.owner, replacement);
    assert_ne!(after.catalog, before.catalog);
    let context = h
        .session_runtime
        .agent_store
        .agent(agent.as_str())
        .expect("agent")
        .initialization_context()
        .expect("installed guide");
    assert!(
        context
            .effective_skills
            .iter()
            .any(|row| row.name.as_str() == "guide" && row.description == "replacement metadata")
    );
    assert!(
        submit_fixture_skill(&mut h, &agent, ":skill guide").contains("replacement guide body")
    );
    Ok(())
}

impl tau_client::TauExtension for GuideProducer {
    type State = (PathBuf, PathBuf);

    fn name(&self) -> &'static str {
        "guide-owner"
    }

    fn register(self, builder: &mut tau_client::ExtensionBuilder<Self::State>) {
        builder.packaged_guides(
            |(file, reference), target| {
                let owner = OwnedCatalog::packaged(target, std::slice::from_ref(file), true)
                    .map_err(|e| tau_client::ClientError::handler(format!("capture: {e:?}")))?;
                let mut advertised = owner.declaration().clone();
                // Model two mount namespaces without userns or privilege. A
                // path that resolves in both must still be opened only on the
                // owner.
                advertised.skills[0].reference_path.clone_from(reference);
                Ok((owner, advertised))
            },
            |(_, catalog)| catalog,
            |(owner, _), read| owner.read(read),
        );
    }
}

#[test]
fn owner_reads_edited_guide_not_harness_shadow() -> Result<(), Box<dyn std::error::Error>> {
    exercise_guide_transport(true)
}

#[test]
fn packaged_skill_settles_readiness_without_downgrading_on_old_harness()
-> Result<(), Box<dyn std::error::Error>> {
    exercise_guide_transport(false)
}

fn exercise_guide_transport(supported: bool) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new().expect("state");
    let owner_path = tmp.path().join("packaged.md");
    let reference = tmp.path().join("reference.md");
    std::fs::write(
        &owner_path,
        "---\nname: packaged\ndescription: a guide\nuser-invocable: true\n---\nfrozen owner body",
    )?;
    std::fs::write(&reference, "wrong harness body")?;
    let mut h = quiet_provider_harness(tmp.path())?;
    let source = crate::test_connection_id("guide-owner");
    let sink = connect_ready_configured_extension(
        &mut h,
        "guide-owner",
        "guide-owner",
        tau_proto::ClientKind::Tool,
    );
    h.extensions
        .entries
        .get_mut(&source)
        .expect("configured producer")
        .state = path_crate_extension::ExtensionState::Spawning;
    let (client, server) = UnixStream::pair()?;
    server.set_read_timeout(Some(Duration::from_secs(5)))?;
    let fixture = (owner_path.clone(), reference.clone());
    let join = std::thread::spawn(move || {
        tau_client::TauExtensionRunner::new(GuideProducer)
            .run(
                client.try_clone().expect("duplicate producer socket"),
                client,
                fixture,
            )
            .expect("run guide producer")
    });
    let mut reader = HarnessInputReader::new(server.try_clone()?);
    let mut writer = HarnessOutputWriter::new(server);
    let hello = reader.read_message()?.expect("producer hello");
    h.handle_extension_message(&source, hello)?;
    let mut configure = sink
        .lock()
        .expect("sink lock")
        .iter()
        .find_map(|f| match &f.frame {
            HarnessOutputMessage::Configure(config) => Some(config.clone()),
            _ => None,
        })
        .expect("harness configure");
    if !supported {
        configure.harness_protocol_version = None;
    }
    writer.write_message(&HarnessOutputMessage::Configure(configure))?;
    loop {
        let frame = reader.read_message()?.expect("producer startup");
        let ready = matches!(frame, HarnessInputMessage::Ready(_));
        h.handle_extension_message(&source, frame)?;
        if ready {
            break;
        }
    }
    let session_id = h.session_runtime.current_session_id.clone();
    let started = Event::SessionStarted(tau_proto::SessionStarted {
        session_id: session_id.clone(),
        reason: tau_proto::SessionStartReason::Initial,
    });
    let replay =
        HarnessOutputMessage::deliver_replay(tau_proto::UnixMicros::now(), started.clone());
    writer.write_message(&HarnessOutputMessage::deliver(started))?;
    for _ in 0..2 {
        let frame = reader
            .read_message()?
            .expect("session declaration or ready");
        if !supported
            && let HarnessInputMessage::Emit(emit) = &frame
            && let Event::ExtensionSessionDiscoverySnapshotDeclared(snapshot) = emit.event.as_ref()
        {
            assert!(snapshot.skills.is_empty() && snapshot.catalog.is_none());
        }
        h.handle_extension_message(&source, frame)?;
    }
    if !supported {
        let role = h.config.selected_role.clone();
        assert!(
            h.required_skill_unavailable_reason(&"packaged".into(), &role)
                .is_some()
        );
        drop(writer);
        drop(reader);
        join.join().expect("producer shutdown");
        return Ok(());
    }
    let accepted = sink
        .lock()
        .expect("sink lock")
        .iter()
        .find_map(|f| match f.frame {
            HarnessOutputMessage::SkillCatalogAccepted(id) => Some(id),
            _ => None,
        })
        .expect("accepted guide registry");
    writer.write_message(&replay)?;
    writer.write_message(&HarnessOutputMessage::SkillCatalogAccepted(accepted))?;
    let role = h.config.selected_role.clone();
    assert!(
        h.required_skill_unavailable_reason(&"packaged".into(), &role)
            .is_none()
    );
    let cid = h.create_durable_user_agent(session_id.clone(), &role);
    let id = durable_agent_id_for_conversation(&h, &cid);
    h.ensure_loaded_agent_for_agent(&cid, &id);
    writer.write_message(&replay)?;
    std::fs::write(&owner_path, "edited owner body")?;
    let mut pending = PendingPrompt::human_ui(":skill packaged arg".into());
    pending.expand_user_skill_on_dispatch = true;
    h.submit_prompt_to_agent(session_id.clone(), id.as_str(), pending.clone())?;
    assert_eq!(prompt_created_count(&h), 0);
    let latest = || {
        sink.lock()
            .expect("sink lock")
            .iter()
            .rev()
            .find_map(|f| match f.frame {
                HarnessOutputMessage::SkillRead(read) => Some(read),
                _ => None,
            })
            .expect("directed live read")
    };
    assert_eq!(latest().catalog, accepted);
    let recall = tau_proto::UiRecallQueuedPrompt {
        session_id: session_id.clone(),
        target_agent_id: Some(id.clone()),
        recall_intent: None,
    };
    for resolved in [false, true] {
        writer.write_message(&HarnessOutputMessage::SkillRead(latest()))?;
        let reply = reader.read_message()?.expect("owner reply");
        assert!(
            matches!(&reply, HarnessInputMessage::SkillReadReply(payload) if payload.outcome.is_ok()),
            "replay before or after acceptance must not republish or invalidate the catalog: {reply:?}"
        );
        h.extensions.resolving_initial_collisions = true;
        if resolved {
            h.handle_extension_message(&source, reply.clone())?;
            assert!(
                h.agent_runtime.agent_registry.agents[&cid]
                    .dispatch
                    .pending_prompts[0]
                    .text
                    .contains("edited owner body")
            );
        }
        h.handle_recall_queued_prompt(&recall);
        h.extensions.resolving_initial_collisions = false;
        h.handle_extension_message(&source, reply)?;
        assert_eq!(prompt_created_count(&h), 0);
        assert!(
            h.agent_runtime.agent_registry.agents[&cid]
                .dispatch
                .pending_prompts
                .is_empty()
        );
        h.submit_prompt_to_agent(session_id.clone(), id.as_str(), pending.clone())?;
    }
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event,
                Event::AgentPromptRecalled(row) if row.text == ":skill packaged arg"
            ))
            .count(),
        2
    );
    let canceled = latest();
    h.handle_cancel_prompt(
        &source,
        &tau_proto::UiCancelPrompt {
            session_id: session_id.clone(),
            target_agent_id: Some(id.clone()),
            agent_prompt_id: None,
        },
    );
    writer.write_message(&HarnessOutputMessage::SkillRead(canceled))?;
    h.handle_extension_message(&source, reader.read_message()?.expect("late owner reply"))?;
    assert!(event_log_events(&h).iter().any(|event| matches!(event,
        Event::AgentPromptRejected(rejected) if rejected.agent_id == id && rejected.class_index == Some(0))));
    assert_eq!(
        prompt_created_count(&h),
        0,
        "late canceled reply injected a prompt"
    );
    std::fs::remove_file(&owner_path)?;
    h.submit_prompt_to_agent(session_id.clone(), id.as_str(), pending.clone())?;
    writer.write_message(&HarnessOutputMessage::SkillRead(latest()))?;
    h.handle_extension_message(
        &source,
        reader.read_message()?.expect("unreadable owner reply"),
    )?;
    assert_eq!(prompt_created_count(&h), 0);
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentPromptRejected(row)
        if row.agent_id == id && row.class_index == Some(0)))
            .count(),
        2
    );
    std::fs::write(&owner_path, "edited owner body")?;
    h.submit_prompt_to_agent(session_id.clone(), id.as_str(), pending)?;
    let request = latest();
    assert_eq!(
        h.submit_prompt_to_agent(
            session_id,
            id.as_str(),
            PendingPrompt::human_ui("later input".into())
        )?,
        crate::turn::PromptSubmission::Queued
    );
    let queue = &h.agent_runtime.agent_registry.agents[&cid]
        .dispatch
        .pending_prompts;
    assert_eq!(
        queue
            .iter()
            .map(|prompt| prompt.text.as_str())
            .collect::<Vec<_>>(),
        [":skill packaged arg", "later input"]
    );
    assert_ne!(request.request_id, canceled.request_id);
    writer.write_message(&HarnessOutputMessage::SkillRead(request))?;
    let reply = reader.read_message()?.expect("owner reply");
    let HarnessInputMessage::SkillReadReply(payload) = &reply else {
        panic!("expected owner reply")
    };
    h.finish_skill_read(&crate::test_connection_id("other-owner"), *payload.clone());
    let mut wrong_slot = *payload.clone();
    wrong_slot.request.entry.0 += 1;
    h.finish_skill_read(&source, wrong_slot);
    assert_eq!(
        prompt_created_count(&h),
        0,
        "unbound reply must not consume the live wait"
    );
    h.handle_extension_message(&source, reply.clone())?;
    h.handle_extension_message(&source, reply)?;
    assert_eq!(prompt_created_count(&h), 1);
    let rendered = serde_json::to_string(&read_nth_prompt_created(&h, 0).context)?;
    assert!(rendered.contains("edited owner body"));
    assert!(!rendered.contains("wrong harness body"));
    assert!(!rendered.contains("frozen owner body"));
    h.fold_pending_prompts_as_steered(&cid);
    let seen: Vec<_> = event_log_events(&h)
        .into_iter()
        .filter_map(|event| match event {
            Event::AgentPromptSubmitted(row) if row.agent_id == id => Some(row.text),
            Event::AgentPromptSteered(row) if row.agent_id == id => Some(row.text),
            _ => None,
        })
        .collect();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen[0].contains("edited owner body"));
    assert_eq!(seen[1], "later input");
    drop(writer);
    drop(reader);
    join.join().expect("producer shutdown");
    Ok(())
}
