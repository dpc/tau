//! Shared user discovery at load and ordinary active checkpoints.

use super::*;
use crate::event::{HarnessCommand, ShutdownCause};
use crate::harness::idle_session::IdleSession;

fn load(h: &mut Harness, role: &str) -> (AgentId, tau_proto::AgentId) {
    let cid = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), role);
    let id = durable_agent_id_for_conversation(h, &cid);
    h.ensure_loaded_agent_for_agent(&cid, &id);
    (cid, id)
}

fn run_user_command(h: &mut Harness) {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let event = h
            .runtime_io
            .rx
            .recv_timeout(end.saturating_duration_since(Instant::now()))
            .expect("discovery command");
        if let HarnessEvent::Command(command) = event {
            let done = matches!(
                command,
                HarnessCommand::UserDiscoveryScanned(_) | HarnessCommand::AdoptUserDiscovery
            );
            h.handle_harness_command(command).expect("runtime command");
            if done {
                return;
            }
        }
    }
}

#[test]
fn user_refresh_replaces_scoped_instructions_without_a_workdir_change()
-> Result<(), Box<dyn std::error::Error>> {
    use super::workdir_refresh::{initialize_source, refresh_reply};

    let tmp = TempDir::new()?;
    let home = tmp.path();
    let nested = home.join(".config/agents/organization");
    std::fs::create_dir_all(&nested)?;
    let instruction = nested.join("AGENTS.team.md");
    let write_instruction = |body: &str| {
        std::fs::write(
            &instruction,
            format!("---\napplies_to: ~/lab/\n---\n{body}"),
        )
    };
    write_instruction("Initial team guidance.")?;
    let mut h = quiet_provider_harness(home)?;
    h.capture_user_instructions(home);
    connect_ready_configured_extension(&mut h, "shell", "shell", tau_proto::ClientKind::Tool);
    register_discovery_test_provider(&mut h, "shell");
    let role = h.config.selected_role.clone();
    let (cid, id) = load(&mut h, &role);
    let user = skill(&home.join("user.md"), "user", None);
    initialize_source(
        &mut h,
        &id,
        "shell",
        user.clone(),
        skill(&home.join("project.md"), "project", None),
    );
    h.publish_event(
        Some(crate::harness::harness_connection_id()),
        Event::AgentMetadataSet(tau_proto::AgentMetadataSet {
            agent_id: id.clone(),
            key: tau_proto::AgentMetadataKey::new("ext_shell_cwd"),
            value: tau_proto::CborValue::Text(home.join("lab/sub").display().to_string()),
            mutation_id: None,
            inheritable: true,
        }),
    );
    let rev = h.prompt_coordination.context_discovery.pending_agents[&id].revision;
    refresh_reply(&mut h, &id, "shell", rev, vec![user]);
    assert!(
        h.discovery_context_delta(&cid)
            .expect("initial instructions")
            .render()
            .contains("Initial team guidance.")
    );
    assert!(h.deliver_discovery_for_activation(&cid));

    write_instruction("Revised team guidance.")?;
    h.prompt_coordination.context_discovery.user.next_scan = Some(Instant::now());
    assert!(h.refresh_discovery_if_due(&cid));
    assert!(!h.agent_context_ready_for(&cid));
    run_user_command(&mut h);
    assert!(h.agent_context_ready_for(&cid));
    let delta = h
        .discovery_context_delta(&cid)
        .expect("refreshed instructions");
    assert!(delta.classified_envelopes().iter().any(|(authority, text)| {
        *authority == tau_proto::ContextAuthority::User
            && text == &format!(
                "<agents_md applies_to=\"{}\" updated=\"true\">\nRevised team guidance.\n</agents_md>",
                home.join("lab").display()
            )
    }));
    assert!(!delta.render().contains("AGENTS.team.md"));
    assert_eq!(prompt_created_count(&h), 0);
    Ok(())
}

#[test]
fn user_refresh_shares_one_catalog_across_new_and_active_agents()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let home = tmp.path().join("home");
    let extra_root = tmp.path().join("extra");
    let root = extra_root.join("skills");
    std::fs::create_dir_all(&root)?;
    let write_skill = |name: &str, policy: &str| {
        std::fs::write(
            root.join(format!("{name}.md")),
            format!("---\nname: {name}\ndescription: A guide\n{policy}---\nBody"),
        )
    };
    write_skill("old-guide", "")?;
    let mut h = quiet_provider_harness(tmp.path())?;
    let role = h.config.selected_role.clone();
    let restricted = "restricted";
    h.config
        .available_roles
        .insert(restricted.into(), h.config.available_roles[&role].clone());
    h.capture_user_roots(Some(home), true, [extra_root.clone()]);
    let (active_cid, active) = load(&mut h, &role);
    let (idle_cid, idle) = load(&mut h, restricted);
    h.apply_fixture_session(
        &crate::test_connection_id("project"),
        snapshot(
            vec![skill(&tmp.path().join("project.md"), "project-guide", None)],
            vec![],
        ),
    );
    std::fs::remove_file(root.join("old-guide.md"))?;
    write_skill("new-guide", &format!("only-roles: [{role}]\n"))?;
    std::fs::write(extra_root.join("AGENTS.md"), "new user instructions")?;
    assert!(!h.refresh_discovery_if_due(&active_cid));
    h.prompt_coordination.context_discovery.user.next_scan = Some(Instant::now());
    let (fresh_cid, fresh) = load(&mut h, &role);
    assert!(!h.agent_context_ready_for(&fresh_cid));
    assert!(h.refresh_discovery_if_due(&active_cid));
    run_user_command(&mut h);
    for id in [&fresh, &active] {
        let view = &h.prompt_coordination.context_discovery.frozen_agents[id];
        assert!(view.skills.contains_key("new-guide"));
        assert!(!view.skills.contains_key("old-guide"));
        assert!(
            view.inputs
                .agents_files
                .iter()
                .any(|file| file.content == "new user instructions")
        );
    }
    assert!(
        h.prompt_coordination.context_discovery.frozen_agents[&fresh]
            .skills
            .contains_key("project-guide")
    );
    assert!(
        !h.prompt_coordination.context_discovery.frozen_agents[&active]
            .skills
            .contains_key("project-guide")
    );
    assert!(
        h.prompt_coordination.context_discovery.frozen_agents[&idle]
            .skills
            .contains_key("old-guide")
    );
    std::fs::remove_file(root.join("new-guide.md"))?;
    assert!(h.refresh_discovery_if_due(&idle_cid));
    run_user_command(&mut h);
    let view = &h.prompt_coordination.context_discovery.frozen_agents[&idle];
    assert!(!view.skills.contains_key("old-guide"));
    assert!(!view.skills.contains_key("new-guide"));
    let (_, cached) = load(&mut h, &role);
    assert!(
        h.prompt_coordination.context_discovery.frozen_agents[&cached]
            .skills
            .contains_key("new-guide")
    );
    assert_eq!(prompt_created_count(&h), 0);
    Ok(())
}

#[test]
fn user_refresh_timeout_rearms_idle_shutdown_before_waiting()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let mut h = quiet_provider_harness(tmp.path())?;
    let role = h.config.selected_role.clone();
    h.capture_user_instructions(tmp.path());
    h.prompt_coordination.context_discovery.user.next_scan = Some(Instant::now());
    let (cid, _) = load(&mut h, &role);
    assert!(!h.agent_context_ready_for(&cid));

    let limit = Duration::from_secs(1);
    h.config.accepted_harness_settings.session_idle_shutdown = Some("1s".parse()?);
    h.runtime_io.idle_session = IdleSession::new(Some(limit));
    h.checkpoint_idle_session(Instant::now(), false);
    assert_eq!(h.runtime_io.idle_session.deadline(), None);

    let now = Instant::now();
    h.prompt_coordination.context_discovery.user.deadline = Some(now);
    // Bound the wait even if the regression leaves it without an idle deadline.
    // Inspect the clock before the outer loop can handle any queued event.
    h.runtime_io
        .tx
        .send(HarnessEvent::Command(HarnessCommand::Shutdown(
            ShutdownCause::ExternalSignal,
        )))?;
    h.next_runtime_event();

    assert!(h.agent_context_ready_for(&cid));
    assert!(
        h.runtime_io
            .idle_session
            .deadline()
            .is_some_and(|deadline| deadline >= now + limit),
        "the discovery timeout must start a fresh idle window before the runtime waits",
    );
    Ok(())
}

#[test]
fn user_refresh_timeout_releases_load_and_discards_late_scan()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let mut h = quiet_provider_harness(tmp.path())?;
    let role = h.config.selected_role.clone();
    h.capture_user_instructions(tmp.path());
    let root = tmp.path().join(".agents/skills");
    std::fs::create_dir_all(&root)?;
    std::fs::write(
        root.join("late.md"),
        "---\nname: late\ndescription: Late result\n---\nLate",
    )?;
    h.prompt_coordination.context_discovery.user.next_scan = Some(Instant::now());
    let (cid, id) = load(&mut h, &role);
    assert!(!h.agent_context_ready_for(&cid));
    h.process_discovery_refresh_deadlines(
        h.next_discovery_refresh_deadline().expect("scan deadline"),
    );
    assert!(h.agent_context_ready_for(&cid));
    run_user_command(&mut h);
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("late")
    );
    assert!(
        !h.prompt_coordination.context_discovery.frozen_agents[&id]
            .skills
            .contains_key("late")
    );
    assert_eq!(prompt_created_count(&h), 0);
    Ok(())
}

/// A skill command can be the first activity after a rename. A concurrent cwd
/// mutation supersedes only the shell scan; both owners must settle before
/// expanding the command or sending its single inference.
#[test]
fn user_refresh_invocation_waits_for_shared_scan_and_superseding_cwd()
-> Result<(), Box<dyn std::error::Error>> {
    use super::workdir_refresh::{commit_cwd, initialize_source, refresh_reply};
    let tmp = TempDir::new()?;
    let mut h = quiet_provider_harness(tmp.path())?;
    h.capture_user_instructions(tmp.path());
    connect_ready_configured_extension(&mut h, "shell", "shell", tau_proto::ClientKind::Tool);
    register_discovery_test_provider(&mut h, "shell");
    let role = h.config.selected_role.clone();
    let (cid, id) = load(&mut h, &role);
    initialize_source(
        &mut h,
        &id,
        "shell",
        skill(&tmp.path().join("old-user.md"), "old-user", None),
        skill(&tmp.path().join("old-project.md"), "old-project", None),
    );
    let root = tmp.path().join(".agents/skills");
    std::fs::create_dir_all(&root)?;
    std::fs::write(
        root.join("renamed.md"),
        "---\nname: renamed\ndescription: New user skill\n---\nOnly in the refreshed guide",
    )?;
    h.prompt_coordination.context_discovery.user.next_scan = Some(Instant::now());
    h.handle_authenticated_ui_prompt_submitted(
        crate::harness::harness_connection_id(),
        tau_proto::UiPromptSubmitted {
            response_schema: None,
            delivery_delay: None,
            literal: false,
            session_id: h.session_runtime.current_session_id.clone(),
            text: ":skill renamed".into(),
            agent_id: id.clone(),
            message_class: tau_proto::PromptMessageClass::User,
            originator: tau_proto::PromptOriginator::User,
            ctx_id: None,
        },
    )?;
    assert!(!h.agent_context_ready_for(&cid));
    let first = commit_cwd(&mut h, &id, "shell", "first-cwd");
    let hard = commit_cwd(&mut h, &id, "shell", "new-cwd");
    refresh_reply(&mut h, &id, "shell", first, vec![]);
    run_user_command(&mut h);
    assert_eq!(prompt_created_count(&h), 0);
    assert!(!h.agent_context_ready_for(&cid));
    refresh_reply(
        &mut h,
        &id,
        "shell",
        hard,
        vec![skill(
            &tmp.path().join("new-project.md"),
            "new-project",
            None,
        )],
    );
    assert_eq!(prompt_created_count(&h), 1);
    assert!(event_log_events(&h).iter().any(|event|matches!(event,Event::AgentPromptSubmitted(submitted) if submitted.text.contains("Only in the refreshed guide"))));
    let skills = &h.prompt_coordination.context_discovery.frozen_agents[&id].skills;
    assert!(skills.contains_key("new-project"));
    assert!(!skills.contains_key("old-project"));
    Ok(())
}
