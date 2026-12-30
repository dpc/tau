//! Atomic discovery snapshot regressions.

mod installed_extensions;
mod lazy_delivery;
mod owner_transport;
mod user_refresh;
mod workdir_refresh;

use std::collections::HashMap;
use std::os::unix::fs::symlink;
use std::process::Command;

use super::*;
use crate::harness::tests::dispatch::provider_text_response;
use crate::harness::{PendingRenderedPreview, PendingRenderedPrompt};
use crate::internal_tools::InternalToolHost;
use crate::settings::Config;
use crate::{event_log as path_crate_event_log, extension as path_crate_extension};

fn submit_fixture_skill(h: &mut Harness, agent: &tau_proto::AgentId, text: &str) -> String {
    let index = usize::try_from(prompt_created_count(h)).expect("fixture prompt count");
    let mut pending = PendingPrompt::human_ui(text.to_owned());
    pending.expand_user_skill_on_dispatch = true;
    h.submit_prompt_to_agent(
        h.session_runtime.current_session_id.clone(),
        agent.as_str(),
        pending,
    )
    .expect("queue explicit invocation");
    skill_fixture::serve(h);
    let created = read_nth_prompt_created(h, index);
    let submitted = event_log_events(h)
        .into_iter()
        .rev()
        .find_map(|event| match event {
            Event::AgentPromptSubmitted(prompt) if &prompt.agent_id == agent => Some(prompt.text),
            _ => None,
        })
        .expect("committed expanded prompt");
    h.handle_provider_response_finished(provider_text_response(
        &created.agent_prompt_id,
        created.agent_id,
        "done",
    ))
    .expect("settle fixture response");
    submitted
}

/// Real configured startup captures HOME even with no shell or project scanner.
#[test]
fn configured_user_instructions_without_shell() {
    const CHILD: &str = "TAU_TEST_CONFIGURED_USER_INSTRUCTIONS";
    if std::env::var_os(CHILD).is_none() {
        let home = TempDir::new().expect("isolated harness home");
        let root = home.path().join(".agents");
        std::fs::create_dir(&root).expect("user root");
        let skills = root.join("skills/user-note");
        std::fs::create_dir_all(&skills).expect("user skill root");
        std::fs::write(
            skills.join("SKILL.md"),
            "---\ndescription: A user note\n---\nlocal user text",
        )
        .expect("write user skill");
        std::fs::write(root.join("AGENTS.md"), "harness user text").expect("user instructions");
        let output = Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "harness::tests::interception::session_discovery::configured_user_instructions_without_shell", "--nocapture"])
            .env_clear()
            .env(CHILD, "1")
            .env("HOME", home.path())
            .current_dir(home.path())
            .output()
            .expect("run with isolated HOME");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let tmp = TempDir::new().expect("state");
    let mut h = Harness::from_config(
        &Config::default(),
        tmp.path(),
        tau_config::settings::TauDirs {
            config_dir: None,
            state_dir: Some(tmp.path().to_owned()),
        },
        "s1",
        tau_proto::SessionStartReason::Initial,
        crate::HarnessStorageMode::SessionEphemeral,
        Some(Default::default()),
    )
    .expect("configured startup without extensions");
    let role = h.config.selected_role.clone();
    assert!(
        h.required_skill_unavailable_reason(&"user-note".into(), &role)
            .is_none()
    );
    let cid = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    let path = dirs::home_dir().expect("home").join(".agents/AGENTS.md");
    std::fs::remove_file(&path).expect("delete after capture");
    let initial = h.discovery_context_delta(&cid).expect("captured discovery");
    assert!(initial.render().contains(&format!(
        "<agents_md path=\"{}\">\nharness user text\n</agents_md>",
        path.display()
    )));
    h.shutdown().expect("shutdown");
}

pub(in crate::harness::tests) fn skill(
    path: &std::path::Path,
    name: &str,
    modified: Option<i64>,
) -> tau_proto::DiscoverySkillCandidate {
    std::fs::write(
        path,
        format!("---\nname: {name}\ndescription: {name}\n---\nbody {name}\n"),
    )
    .expect("write skill");
    tau_proto::DiscoverySkillCandidate {
        scope: tau_proto::DiscoveryScope::Other,
        visibility: Default::default(),
        name: name.into(),
        description: format!("{name} description"),
        file_path: path.to_path_buf(),
        add_to_prompt: true,
        user_invocable: true,
        disable_model_invocation: false,
        argument_hint: Some("[args]".to_owned()),
        sampled_modified: modified.map(tau_proto::DiscoveryModifiedMicros::new),
    }
}

#[test]
fn local_user_instructions_keep_in_budget_files_independently_of_skills()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = TempDir::new()?;
    let home = tmp.path().join("home");
    let root = home.join(".agents");
    std::fs::create_dir_all(root.join("skills"))?;
    std::fs::write(root.join("AGENTS.md"), "first user instruction")?;
    // Exceed the complete wire-catalog limit, but not the per-file limit.
    let content = "x".repeat(1024 * 1024);
    for index in 0..5 {
        std::fs::write(root.join(format!("AGENTS.{index}.md")), &content)?;
    }
    std::fs::write(
        root.join("skills/side.md"),
        "---\nname: side\ndescription: Side guide\n---\nside",
    )?;
    let mut h = quiet_provider_harness(tmp.path())?;
    h.capture_user_instructions(&home);
    let state = &h.prompt_coordination.context_discovery;
    assert_eq!(
        state
            .agents_files
            .first()
            .expect("retained instructions")
            .content,
        "first user instruction"
    );
    assert!(state.skills.contains_key("side"));
    Ok(())
}

pub(in crate::harness::tests) fn snapshot(
    skills: Vec<tau_proto::DiscoverySkillCandidate>,
    agents_files: Vec<tau_proto::DiscoveryAgentsFile>,
) -> tau_proto::ExtensionSessionDiscoverySnapshotDeclared {
    skill_fixture::session(tau_proto::ExtensionSessionDiscoverySnapshotDeclared {
        catalog: None,
        frontmatter_diagnostics: Vec::new(),
        session_id: "s1"
            .parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        skills,
        agents_files,
    })
}

/// Hold fresh agents at the real discovery barrier instead of replacing an
/// already-installed initialization in strict-startup fixtures.
fn register_discovery_test_provider(h: &mut Harness, source: &str) {
    h.handle_extension_message(
        &crate::test_connection_id(source),
        HarnessInputMessage::Subscribe(Subscribe {
            historical_selectors: Vec::new(),
            live_selectors: vec![EventSelector::Exact(
                tau_proto::EventName::SESSION_AGENT_LOADED,
            )],
        }),
    )
    .expect("subscribe to agent loads");
    h.handle_extension_event_inner(
        &crate::test_connection_id(source),
        Event::ExtensionContextProviderRegister(tau_proto::ExtensionContextProviderRegister {}),
    )
    .expect("register context provider");
}

/// Role filtering follows collision selection, freezes independently per agent,
/// and strips only visible AGENTS headers without changing the shared
/// inventory.
#[test]
fn context_role_policy_freezes_winners_and_independent_agents_files() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let role = h.config.selected_role.clone();
    let other_role = "other-context-role";
    h.config.available_roles.insert(
        other_role.to_owned(),
        h.config.available_roles[&role].clone(),
    );
    h.config.available_role_groups = vec![tau_proto::HarnessRoleGroup {
        name: "actual-context-group".to_owned(),
        roles: vec![other_role.to_owned()],
    }];
    let mut restricted = skill(&tmp.path().join("winner.md"), "same", Some(9));
    restricted.visibility.only_roles = Some(vec![other_role.to_owned()]);
    let mut shared = skill(&tmp.path().join("shared.md"), "shared", None);
    shared.visibility.except_roles = vec![other_role.to_owned()];
    shared.visibility.only_role_groups = Some(vec![role.clone()]);
    h.apply_fixture_session(
        &crate::test_connection_id("lower"),
        snapshot(
            vec![skill(&tmp.path().join("lower.md"), "same", Some(1))],
            vec![],
        ),
    );
    h.apply_fixture_session(
        &crate::test_connection_id("winner"),
        snapshot(
            vec![restricted, shared],
            vec![
                tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::Other,
                    display_path: None,
                    file_path: tmp.path().join("AGENTS.md"),
                    content: "common instructions".to_owned(),
                },
                tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::Other,
                    display_path: None,
                    file_path: tmp.path().join("AGENTS.other.md"),
                    content: "---\nonly-role-groups: [actual-context-group]\n---\nother-only instructions".to_owned(),
                },
                tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::Other,
                    display_path: None,
                    file_path: tmp.path().join("AGENTS.invalid.md"),
                    content: "---\nonly-roles: invalid\n---\nrecovered instructions".to_owned(),
                },
            ],
        ),
    );
    assert!(
        h.required_skill_unavailable_reason(&"same".into(), &role)
            .is_some()
    );
    assert!(
        h.required_skill_unavailable_reason(&"same".into(), other_role)
            .is_none()
    );
    let first_cid =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    let second_cid =
        h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), other_role);
    let first = durable_agent_id_for_conversation(&h, &first_cid);
    let second = durable_agent_id_for_conversation(&h, &second_cid);
    h.ensure_loaded_agent_for_agent(&first_cid, &first);
    h.ensure_loaded_agent_for_agent(&second_cid, &second);
    let frozen = &h.prompt_coordination.context_discovery.frozen_agents;
    assert!(!frozen[&first].skills.contains_key("same"));
    assert!(frozen[&first].skills.contains_key("shared"));
    assert!(frozen[&second].skills.contains_key("same"));
    assert!(!frozen[&second].skills.contains_key("shared"));
    for (agent_id, other_visible) in [(&first, false), (&second, true)] {
        let context = h
            .session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("agent")
            .initialization_context()
            .expect("frozen context");
        let body = context
            .discovery_items
            .iter()
            .map(|item| item.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(body.contains("common instructions"));
        assert!(body.contains("recovered instructions"));
        assert_eq!(body.contains("other-only instructions"), other_visible);
        assert!(!body.contains("only-roles:"));
        assert!(!body.contains("only-role-groups:"));
    }
    assert!(
        h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("same")
    );
    assert!(h.expand_user_skill_command(&first, ":skill same").is_err());
    let model_skills = InternalToolHost::new(&mut h).discovered_skills(&first_cid);
    assert!(!model_skills.iter().any(|skill| skill.name == "same"));
    assert!(model_skills.iter().any(|skill| skill.name == "shared"));
    std::fs::write(
        tmp.path().join("shared.md"),
        "---\nonly-roles: []\n---\nLIVE BODY despite newly hidden policy",
    )
    .expect("live policy edit");
    assert!(submit_fixture_skill(&mut h, &first, ":skill shared").contains("LIVE BODY"));
    assert!(
        InternalToolHost::new(&mut h)
            .discovered_skills(&first_cid)
            .iter()
            .any(|skill| skill.name == "shared")
    );
    std::fs::write(
        tmp.path().join("shared.md"),
        "---\ninvalid: [\nRAW LIVE BODY",
    )
    .expect("malformed live edit");
    assert!(
        submit_fixture_skill(&mut h, &first, ":skill shared")
            .contains("---\ninvalid: [\nRAW LIVE BODY")
    );
    assert!(
        h.runtime_io
            .replayable_harness_notices
            .iter()
            .any(|notice| notice.message.contains("shared.md")
                && notice.purpose == tau_proto::NoticePurpose::Alert)
    );
    let before = h.runtime_io.replayable_harness_notices.len();
    std::fs::write(
        tmp.path().join("shared.md"),
        "---\nname: [bad]\ndescription: live\nuser-invocable: maybe\n---\nSCALAR LIVE BODY",
    )
    .expect("malformed scalar edit");
    assert!(submit_fixture_skill(&mut h, &first, ":skill shared").contains("SCALAR LIVE BODY"));
    assert!(
        h.runtime_io.replayable_harness_notices[before..]
            .iter()
            .any(|notice| notice.message.contains("shared.md")
                && notice.message.contains("user-invocable")
                && notice.purpose == tau_proto::NoticePurpose::Alert)
    );
    h.apply_fixture_session(
        &crate::test_connection_id("winner"),
        snapshot(Vec::new(), Vec::new()),
    );
    assert!(
        !h.prompt_coordination.context_discovery.frozen_agents[&first]
            .skills
            .contains_key("same")
    );
    assert!(
        h.prompt_coordination.context_discovery.frozen_agents[&second]
            .skills
            .contains_key("same")
    );
}

/// Admitted malformed headers must retain Warning+Alert notices, whereas stale
/// per-agent scans cannot create warnings or mutate a pending initialization.
#[test]
fn context_frontmatter_diagnostics_are_alerts_only_for_current_snapshots() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let diagnostic = tau_proto::DiscoveryFrontmatterDiagnostic {
        file_path: tmp.path().join("bad/SKILL.md"),
        message: "only-roles must be a list".to_owned(),
    };
    let mut declared = snapshot(Vec::new(), Vec::new());
    declared.frontmatter_diagnostics.push(diagnostic.clone());
    h.apply_fixture_session(&crate::test_connection_id("source"), declared);
    let notice = h
        .runtime_io
        .replayable_harness_notices
        .last()
        .expect("retained warning");
    assert_eq!(notice.level, tau_proto::NoticeLevel::Warning);
    assert_eq!(notice.purpose, tau_proto::NoticePurpose::Alert);
    assert!(
        notice
            .message
            .contains(&diagnostic.file_path.display().to_string())
    );
    let before = h.runtime_io.replayable_harness_notices.len();
    h.apply_fixture_agent(
        &crate::test_connection_id("source"),
        tau_proto::ExtensionAgentDiscoverySnapshotDeclared {
            catalog: None,
            workdir_binding: None,
            refresh_id: None,
            discovery_error: None,
            frontmatter_diagnostics: vec![diagnostic],
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: tau_proto::AgentId::parse("not-loaded").expect("id"),
            agent_initialization_id: tau_proto::AgentInitializationId::parse("stale").expect("id"),
            skills: Vec::new(),
            agents_files: Vec::new(),
        },
    );
    assert_eq!(h.runtime_io.replayable_harness_notices.len(), before);

    let sink = connect_test_client(&mut h, "late-frontmatter-ui", tau_proto::ClientKind::Ui);
    h.handle_client_event(
        "late-frontmatter-ui",
        TestProtocolItem::Message(subscribe_history_and_live(vec![EventSelector::Exact(
            tau_proto::EventName::HARNESS_NOTICE,
        )])),
    )
    .expect("subscribe");
    assert!(sink.lock().expect("sink").iter().any(|frame| matches!(
        peel_inner_event(&frame.frame),
        Some(Event::HarnessNotice(notice))
            if notice.purpose == tau_proto::NoticePurpose::Alert
                && notice.level == tau_proto::NoticeLevel::Warning
                && notice.message.contains("bad/SKILL.md")
    )));
}

/// Required-skill checks consume the producer's frozen sample, not a later
/// read of the display path. A new scan can change the sampled warning.
#[test]
fn context_required_skill_preflight_uses_owner_sample() {
    let tmp = TempDir::new().expect("state");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let role = h.config.selected_role.clone();
    let path = tmp.path().join("required.md");
    let candidate = skill(&path, "required", None);
    std::fs::write(
        &path,
        "---\nname: required\ndescription: live\nadvertise: maybe\n---\nbody",
    )
    .expect("write required skill");
    h.apply_fixture_session(
        &crate::test_connection_id("source"),
        snapshot(vec![candidate], vec![]),
    );
    std::fs::remove_file(&path).expect("delete sampled skill");
    let before = h.runtime_io.replayable_harness_notices.len();
    assert!(
        h.required_skill_unavailable_reason(&"required".into(), &role)
            .is_none()
    );
    assert!(
        h.runtime_io.replayable_harness_notices[before..]
            .iter()
            .any(|notice| notice.message.contains("advertise")
                && notice.purpose == tau_proto::NoticePurpose::Alert)
    );
}

/// Mandatory diagnostics reserve bounded admission capacity before ordinary or
/// invalid items, so a full inventory cannot silence a malformed-file warning.
#[test]
fn context_frontmatter_diagnostics_cannot_be_starved_by_inventory() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let candidate = skill(&tmp.path().join("ordinary.md"), "ordinary", None);
    let mut declared = snapshot(
        vec![candidate; crate::harness::MAX_DISCOVERY_SNAPSHOT_ITEMS + 1],
        vec![tau_proto::DiscoveryAgentsFile {
            scope: tau_proto::DiscoveryScope::Other,
            display_path: None,
            file_path: tmp.path().join("AGENTS.md"),
            content: "---\nonly-roles: engineer\n---\nbody".into(),
        }],
    );
    declared
        .frontmatter_diagnostics
        .push(tau_proto::DiscoveryFrontmatterDiagnostic {
            file_path: tmp.path().join("bad.md"),
            message: "reserved mandatory warning".to_owned(),
        });
    h.apply_fixture_session(&crate::test_connection_id("source"), declared);
    assert!(
        h.runtime_io
            .replayable_harness_notices
            .iter()
            .any(|notice| notice.message.contains("bad.md")
                && notice.message.contains("reserved mandatory warning")
                && notice.purpose == tau_proto::NoticePurpose::Alert)
    );
    assert!(
        h.runtime_io
            .replayable_harness_notices
            .iter()
            .any(|notice| notice.message.contains("AGENTS.md")
                && notice.message.contains("only-roles")
                && notice.purpose == tau_proto::NoticePurpose::Alert)
    );
    assert!(
        h.prompt_coordination
            .context_discovery
            .agents_files
            .is_empty()
    );
}

/// Agent-specific exclusions cannot pass initialization merely because session
/// preflight found the required winner in the shared inventory.
#[test]
fn context_required_skill_is_validated_against_agent_specific_eligibility() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let role = h.config.selected_role.clone();
    let candidate = skill(&tmp.path().join("required.md"), "required", None);
    h.apply_fixture_session(
        &crate::test_connection_id("source"),
        snapshot(vec![candidate.clone()], Vec::new()),
    );
    h.config
        .available_roles
        .get_mut(&role)
        .expect("role")
        .required_skills = vec!["required".into()];
    assert!(
        h.required_skill_unavailable_reason(&"required".into(), &role)
            .is_none()
    );
    connect_ready_configured_extension(&mut h, "source", "source", tau_proto::ClientKind::Tool);
    register_discovery_test_provider(&mut h, "source");
    let cid = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    assert!(
        h.session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("fresh agent")
            .initialization_context()
            .is_none()
    );
    let init = tau_proto::AgentInitializationId::parse("agent-specific").expect("id");
    h.prompt_coordination
        .context_discovery
        .pending_agents
        .insert(
            agent_id.clone(),
            AgentDiscovery {
                user_generation: 0,
                user_refresh_revision: None,
                revision: 0,
                publishing_revision: None,
                retained_install: None,
                pre_binding_mutations: Default::default(),
                superseded_refreshes: Vec::new(),
                agent_sources: Default::default(),
                catalog_ids: HashMap::new(),
                workdir_sources: HashMap::new(),
                initialization_id: init.clone(),
                skill_candidates: Default::default(),
                skills: Default::default(),
                agents_files: Vec::new(),
                waiting_on: Default::default(),
            },
        );
    let mut hidden = candidate;
    hidden.visibility.except_roles = vec![role];
    h.apply_fixture_agent(
        &crate::test_connection_id("source"),
        tau_proto::ExtensionAgentDiscoverySnapshotDeclared {
            catalog: None,
            workdir_binding: None,
            refresh_id: None,
            discovery_error: None,
            frontmatter_diagnostics: Vec::new(),
            session_id: h.session_runtime.current_session_id.clone(),
            agent_id: agent_id.clone(),
            agent_initialization_id: init.clone(),
            skills: vec![hidden],
            agents_files: Vec::new(),
        },
    );
    let error = h
        .finalize_agent_discovery(&agent_id)
        .expect_err("required skill excluded");
    assert!(error.to_string().contains("required skill(s) unavailable"));
    assert!(
        h.prompt_coordination
            .context_discovery
            .frozen_agents
            .get(&agent_id)
            .is_none_or(|frozen| frozen.initialization_id != init)
    );
    assert!(
        h.session_runtime
            .agent_store
            .agent(agent_id.as_str())
            .expect("agent")
            .initialization_context()
            .is_none_or(|context| context.agent_initialization_id != init)
    );
}

/// Final ready and disconnect callbacks must reject only the affected agent,
/// preserve the harness, and release pending initialization/preview ownership.
#[test]
fn context_required_skill_callback_failure_is_agent_local() {
    for disconnect in [false, true] {
        let tmp = TempDir::new().expect("tempdir");
        let mut h = quiet_provider_harness(tmp.path()).expect("harness");
        connect_ready_configured_extension(
            &mut h,
            "required-source",
            "required-source",
            tau_proto::ClientKind::Tool,
        );
        let role = h.config.selected_role.clone();
        let survivor =
            h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
        register_discovery_test_provider(&mut h, "required-source");
        let cid = h.create_durable_user_agent(h.session_runtime.current_session_id.clone(), &role);
        let agent_id = durable_agent_id_for_conversation(&h, &cid);
        assert!(
            h.session_runtime
                .agent_store
                .agent(agent_id.as_str())
                .expect("fresh agent")
                .initialization_context()
                .is_none()
        );
        let init = tau_proto::AgentInitializationId::parse("required-failure").expect("init");
        h.config
            .available_roles
            .get_mut(&role)
            .expect("role")
            .required_skills = vec!["unavailable".into()];
        h.prompt_coordination
            .context_discovery
            .pending_agents
            .insert(
                agent_id.clone(),
                AgentDiscovery {
                    user_generation: 0,
                    user_refresh_revision: None,
                    revision: 0,
                    publishing_revision: None,
                    retained_install: None,
                    pre_binding_mutations: Default::default(),
                    superseded_refreshes: Vec::new(),
                    agent_sources: Default::default(),
                    catalog_ids: HashMap::new(),
                    workdir_sources: HashMap::new(),
                    initialization_id: init.clone(),
                    skill_candidates: Default::default(),
                    skills: Default::default(),
                    agents_files: Vec::new(),
                    waiting_on: [crate::test_connection_id("required-source")]
                        .into_iter()
                        .collect(),
                },
            );
        let sink = connect_test_client(&mut h, "failed-preview", tau_proto::ClientKind::Ui);
        h.prompt_coordination
            .context_discovery
            .pending_rendered_prompts
            .insert(
                agent_id.clone(),
                PendingRenderedPreview {
                    requests: vec![PendingRenderedPrompt::Prompt {
                        connection_id: crate::test_connection_id("failed-preview"),
                        request_id: "required-preview".to_owned(),
                        role: role.clone(),
                        enable_agents_md: true,
                    }],
                    deadline: Instant::now(),
                },
            );
        if disconnect {
            h.handle_disconnect(&crate::test_connection_id("required-source"));
        } else {
            h.handle_extension_event_inner(
                &crate::test_connection_id("required-source"),
                Event::ExtensionContextReady(tau_proto::ExtensionContextReady {
                    session_id: h.session_runtime.current_session_id.clone(),
                    agent_id: agent_id.clone(),
                    agent_initialization_id: init,
                }),
            )
            .expect("ready rejection must not escape to harness pending_error");
        }
        assert!(h.runtime_io.publication.pending_error.is_none());
        assert!(
            h.agent_runtime
                .agent_registry
                .agents
                .contains_key(&survivor)
        );
        assert!(!h.agent_runtime.agent_registry.agents.contains_key(&cid));
        assert!(
            !h.prompt_coordination
                .context_discovery
                .pending_agents
                .contains_key(&agent_id)
        );
        assert!(
            !h.prompt_coordination
                .context_discovery
                .pending_rendered_prompts
                .contains_key(&agent_id)
        );
        assert!(sink.lock().expect("sink").iter().any(|frame| matches!(
            &frame.frame,
            HarnessOutputMessage::RenderedPromptResult(result)
                if result.request_id == "required-preview"
                    && result.error.as_deref().is_some_and(|error| error.contains("required skill"))
        )));
    }
}

fn connect_snapshot_interceptor(h: &mut Harness, selector: tau_proto::EventName) {
    connect_test_tool(h, "snapshot-interceptor");
    h.handle_extension_event(
        "snapshot-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(selector)],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("register snapshot interceptor");
}

fn source_committed(h: &Harness, source: &str, predicate: impl Fn(&Event) -> bool) -> bool {
    let mut seq = path_crate_event_log::EventLogSeq::new(0);
    while let Some(entry) = h.runtime_io.event_log.get_next_from(seq) {
        seq = entry.seq.next();
        if entry.source.as_deref() == Some(source) && predicate(&entry.event) {
            return true;
        }
    }
    false
}

/// A complete source replacement supports every positive and removal mutation
/// without exposing intermediate source state.
#[test]
fn complete_source_snapshot_atomically_adds_updates_deletes_renames_and_clears() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let one = tmp.path().join("one.md");
    let two = tmp.path().join("two.md");

    h.apply_fixture_session(
        &crate::test_connection_id("source"),
        snapshot(vec![skill(&one, "one", Some(1))], vec![]),
    );
    assert!(
        h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("one")
    );

    h.apply_fixture_session(
        &crate::test_connection_id("source"),
        snapshot(vec![skill(&two, "two", Some(2))], vec![]),
    );
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("one")
    );
    assert!(
        h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("two")
    );
    assert_eq!(
        h.prompt_coordination.context_discovery.skills[&tau_proto::SkillName::new("two")]
            .argument_hint
            .as_deref(),
        Some("[args]")
    );

    h.apply_fixture_session(
        &crate::test_connection_id("source"),
        snapshot(vec![], vec![]),
    );
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("two")
    );
}

/// Equal timestamps preserve insertion order and source removal reveals the
/// next collision candidate.
#[test]
fn collision_update_and_source_clear_fall_back_with_stable_equal_mtime_order() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let first = tmp.path().join("first.md");
    let second = tmp.path().join("second.md");

    h.apply_fixture_session(
        &crate::test_connection_id("first"),
        snapshot(vec![skill(&first, "same", Some(7))], vec![]),
    );
    h.apply_fixture_session(
        &crate::test_connection_id("second"),
        snapshot(vec![skill(&second, "same", Some(7))], vec![]),
    );
    assert_eq!(
        h.prompt_coordination.context_discovery.skills[&tau_proto::SkillName::new("same")]
            .source
            .file_path(),
        Some(first.as_path())
    );

    h.apply_fixture_session(
        &crate::test_connection_id("first"),
        snapshot(vec![], vec![]),
    );
    assert_eq!(
        h.prompt_coordination.context_discovery.skills[&tau_proto::SkillName::new("same")]
            .source
            .file_path(),
        Some(second.as_path())
    );
}

/// Invalid and duplicate items are omitted while valid siblings still replace
/// the source atomically.
#[test]
fn invalid_and_duplicate_items_are_omitted_without_rejecting_valid_replacement() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let valid = tmp.path().join("valid.md");
    let duplicate = tmp.path().join("duplicate.md");
    let invalid = tmp.path().join("invalid.md");
    let agents = tmp.path().join("AGENTS.md");
    let canonical_duplicate = tmp.path().join(".").join("AGENTS.md");

    h.apply_fixture_session(
        &crate::test_connection_id("source"),
        snapshot(
            vec![
                skill(&valid, "valid", None),
                skill(&duplicate, "valid", Some(9)),
                skill(&invalid, "invalid name", None),
            ],
            vec![
                tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::Other,
                    display_path: None,
                    file_path: agents.clone(),
                    content: "first".to_owned(),
                },
                tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::Other,
                    display_path: None,
                    file_path: canonical_duplicate,
                    content: "duplicate".to_owned(),
                },
            ],
        ),
    );

    assert!(
        h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("valid")
    );
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("invalid name")
    );
    assert_eq!(
        h.prompt_coordination.context_discovery.agents_files.len(),
        1
    );
    assert_eq!(
        h.prompt_coordination.context_discovery.agents_files[0].content,
        "first"
    );
}

/// Display metadata must survive validation without changing canonical
/// deduplication or model-visible instruction paths.
#[test]
fn agents_display_paths_preserve_canonical_identity_and_prompt() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let resolved = tmp.path().join("resolved/AGENTS.md");
    std::fs::create_dir(resolved.parent().expect("parent")).expect("mkdir");
    // The producer sees an ordinary file here. In the harness namespace the
    // same spelling resolves elsewhere; neither identity nor text comes from
    // it.
    let unrelated = tmp.path().join("local.md");
    std::fs::write(&unrelated, "unrelated harness instructions").expect("write");
    symlink(&unrelated, &resolved).expect("local symlink");
    let original = tmp.path().join("logical/AGENTS.md");
    h.apply_fixture_session(
        &crate::test_connection_id("source"),
        snapshot(
            vec![],
            vec![
                tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::Other,
                    file_path: resolved.clone(),
                    display_path: Some(original.clone()),
                    content: "resolved instructions".to_owned(),
                },
                tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::Other,
                    file_path: resolved.clone(),
                    display_path: None,
                    content: "duplicate instructions".to_owned(),
                },
            ],
        ),
    );
    let files = &h.prompt_coordination.context_discovery.agents_files;
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].display_path.as_ref(), Some(&original));
    assert_eq!(files[0].file_path, resolved);
    let items = crate::prompt::discovery_context_items(&[], files);
    let prompt = tau_proto::DiscoveryContextDelivery {
        notice_only: false,
        instruction_diffs: None,
        workdirs: vec![],
        scope: items
            .iter()
            .map(tau_proto::DiscoveryContextItem::reference)
            .collect(),
        items,
        updated: Vec::new(),
    }
    .render();
    assert!(prompt.contains(&resolved.display().to_string()));
    assert!(!prompt.contains(&original.display().to_string()));
    assert!(prompt.contains("resolved instructions"));
    assert!(!prompt.contains("duplicate instructions"));
}

/// AGENTS.md ordering follows the complete producer snapshot and an empty
/// replacement clears the source.
#[test]
fn agents_files_keep_declared_order_and_empty_snapshot_removes_them() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let broad = tmp.path().join("AGENTS.md");
    let nested_dir = tmp.path().join("nested");
    std::fs::create_dir(&nested_dir).expect("nested");
    let nested = nested_dir.join("AGENTS.md");
    std::fs::write(&broad, "broad").expect("broad");
    std::fs::write(&nested, "nested").expect("nested");

    h.apply_fixture_session(
        &crate::test_connection_id("source"),
        snapshot(
            vec![],
            vec![tau_proto::DiscoveryAgentsFile {
                scope: tau_proto::DiscoveryScope::Other,
                display_path: None,
                file_path: nested.clone(),
                content: "old nested".to_owned(),
            }],
        ),
    );
    h.apply_fixture_session(
        &crate::test_connection_id("source"),
        snapshot(
            vec![],
            vec![
                tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::Other,
                    display_path: None,
                    file_path: broad.clone(),
                    content: "broad".to_owned(),
                },
                tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::Other,
                    display_path: None,
                    file_path: nested.clone(),
                    content: "nested".to_owned(),
                },
            ],
        ),
    );
    assert_eq!(
        h.prompt_coordination
            .context_discovery
            .agents_files
            .iter()
            .map(|file| file.file_path.clone())
            .collect::<Vec<_>>(),
        vec![
            broad.canonicalize().expect("canonical broad AGENTS path"),
            nested.canonicalize().expect("canonical nested AGENTS path")
        ]
    );

    h.apply_fixture_session(
        &crate::test_connection_id("source"),
        snapshot(vec![], vec![]),
    );
    assert!(
        h.prompt_coordination
            .context_discovery
            .agents_files
            .is_empty()
    );
}

/// A snapshot for another session cannot change the current baseline.
#[test]
fn wrong_session_snapshot_is_effect_free() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let path = tmp.path().join("wrong.md");
    let mut wrong = snapshot(vec![skill(&path, "wrong", None)], vec![]);
    wrong.session_id = "other"
        .parse::<tau_proto::SessionId>()
        .expect("known-safe SessionId must be valid");
    h.apply_fixture_session(&crate::test_connection_id("source"), wrong);
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("wrong")
    );
}

/// Late UIs receive canonical current state without raw declarations or prompt
/// side effects.
#[test]
fn late_ui_gets_one_session_and_one_live_agent_projection_without_raw_declarations() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    let _ = ensure_test_user_agent(&mut h);
    let prompt_side_effects_before = event_log_events(&h)
        .iter()
        .filter(|event| matches!(event, Event::AgentUserMessageInjected(_)))
        .count();
    let sink = connect_test_client(&mut h, "late-discovery-ui", tau_proto::ClientKind::Ui);
    h.handle_client_event(
        "late-discovery-ui",
        TestProtocolItem::Message(subscribe_history_and_live(vec![
            EventSelector::Exact(tau_proto::EventName::HARNESS_SESSION_SKILLS_AVAILABLE),
            EventSelector::Exact(tau_proto::EventName::HARNESS_AGENT_CONTEXT_INITIALIZED),
            EventSelector::Exact(
                tau_proto::EventName::EXTENSION_SESSION_DISCOVERY_SNAPSHOT_DECLARED,
            ),
            EventSelector::Exact(tau_proto::EventName::EXTENSION_AGENT_DISCOVERY_SNAPSHOT_DECLARED),
        ])),
    )
    .expect("subscribe");

    drive_harness_until_history_complete(&mut h);
    let events = sink
        .lock()
        .expect("sink")
        .iter()
        .filter_map(|frame| peel_inner_event(&frame.frame))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::HarnessSessionSkillsAvailable(_)))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::HarnessAgentContextInitialized(_)))
            .count(),
        1
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        Event::ExtensionSessionDiscoverySnapshotDeclared(_)
            | Event::ExtensionAgentDiscoverySnapshotDeclared(_)
    )));
    assert_eq!(
        event_log_events(&h)
            .iter()
            .filter(|event| matches!(event, Event::AgentUserMessageInjected(_)))
            .count(),
        prompt_side_effects_before
    );
}

/// Ordinary publication applies only the committed interceptor replacement and
/// a later dropped snapshot has no state effect.
#[test]
fn session_snapshot_commit_boundary_honors_replace_and_drop() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "snapshot-owner",
        "snapshot-owner",
        tau_proto::ClientKind::Action,
    );
    connect_test_tool(&mut h, "snapshot-interceptor");
    h.handle_extension_event(
        "snapshot-interceptor",
        TestProtocolItem::Message(TestMessage::Intercept(Intercept {
            selectors: vec![EventSelector::Exact(
                tau_proto::EventName::EXTENSION_SESSION_DISCOVERY_SNAPSHOT_DECLARED,
            )],
            priority: InterceptionPriority::new(0),
        })),
    )
    .expect("intercept");
    let original = tmp.path().join("original.md");
    let replacement = tmp.path().join("replacement.md");
    let mut original_snapshot = snapshot(vec![skill(&original, "original", None)], vec![]);
    original_snapshot
        .frontmatter_diagnostics
        .push(tau_proto::DiscoveryFrontmatterDiagnostic {
            file_path: original.clone(),
            message: "uncommitted malformed header".to_owned(),
        });
    h.handle_extension_event_inner(
        &crate::test_connection_id("snapshot-owner"),
        Event::ExtensionSessionDiscoverySnapshotDeclared(original_snapshot.clone()),
    )
    .expect("park original");
    assert!(
        !h.runtime_io
            .replayable_harness_notices
            .iter()
            .any(|notice| notice.message.contains("uncommitted malformed header"))
    );
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("original")
    );
    h.handle_extension_event(
        "snapshot-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(
                Event::ExtensionSessionDiscoverySnapshotDeclared(snapshot(
                    vec![skill(&replacement, "replacement", None)],
                    vec![],
                )),
            ))),
        })),
    )
    .expect("replace");
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("original")
    );
    assert!(
        h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("replacement")
    );

    h.handle_extension_event_inner(
        &crate::test_connection_id("snapshot-owner"),
        Event::ExtensionSessionDiscoverySnapshotDeclared(original_snapshot),
    )
    .expect("park clear");
    h.handle_extension_event(
        "snapshot-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop clear");
    assert!(
        !h.runtime_io
            .replayable_harness_notices
            .iter()
            .any(|notice| notice.message.contains("uncommitted malformed header"))
    );
    assert!(
        h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("replacement")
    );
}

/// Agent snapshots cross ordinary commit but only mutate the exact pending
/// session/agent/initialization tuple.
#[test]
fn agent_snapshot_commit_boundary_rejects_wrong_initialization() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "agent-snapshot-owner",
        "agent-snapshot-owner",
        tau_proto::ClientKind::Core,
    );
    let agent_id = tau_proto::AgentId::parse("snapshot-agent").expect("agent");
    let initialization_id = tau_proto::AgentInitializationId::parse("current-init")
        .expect("test identifier must be valid");
    h.prompt_coordination
        .context_discovery
        .pending_agents
        .insert(
            agent_id.clone(),
            AgentDiscovery {
                user_generation: 0,
                user_refresh_revision: None,
                revision: 0,
                publishing_revision: None,
                retained_install: None,
                pre_binding_mutations: Default::default(),
                superseded_refreshes: Vec::new(),
                agent_sources: Default::default(),
                catalog_ids: HashMap::new(),
                workdir_sources: HashMap::new(),
                initialization_id: initialization_id.clone(),
                skill_candidates: Default::default(),
                skills: Default::default(),
                agents_files: Vec::new(),
                waiting_on: [crate::test_connection_id("agent-snapshot-owner")]
                    .into_iter()
                    .collect(),
            },
        );
    let path = tmp.path().join("agent.md");
    let event = |initialization_id| {
        Event::ExtensionAgentDiscoverySnapshotDeclared(skill_fixture::agent(
            tau_proto::ExtensionAgentDiscoverySnapshotDeclared {
                catalog: None,
                workdir_binding: None,
                refresh_id: None,
                discovery_error: None,
                frontmatter_diagnostics: vec![tau_proto::DiscoveryFrontmatterDiagnostic {
                    file_path: path.clone(),
                    message: "agent-only malformed header".to_owned(),
                }],
                session_id: "s1"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                agent_id: agent_id.clone(),
                agent_initialization_id: initialization_id,
                skills: vec![skill(&path, "agent-skill", None)],
                agents_files: Vec::new(),
            },
            None,
        ))
    };
    h.handle_extension_event_inner(
        &crate::test_connection_id("agent-snapshot-owner"),
        event(
            tau_proto::AgentInitializationId::parse("stale-init")
                .expect("test identifier must be valid"),
        ),
    )
    .expect("stale");
    assert!(
        !h.runtime_io
            .replayable_harness_notices
            .iter()
            .any(|notice| notice.message.contains("agent-only malformed header"))
    );
    assert!(
        h.prompt_coordination.context_discovery.pending_agents[&agent_id]
            .skills
            .is_empty()
    );
    h.handle_extension_event_inner(
        &crate::test_connection_id("agent-snapshot-owner"),
        event(initialization_id),
    )
    .expect("current");
    assert!(
        h.runtime_io
            .replayable_harness_notices
            .iter()
            .any(
                |notice| notice.message.contains("agent-only malformed header")
                    && notice.purpose == tau_proto::NoticePurpose::Alert
            )
    );
    assert!(
        h.prompt_coordination.context_discovery.pending_agents[&agent_id]
            .skills
            .contains_key("agent-skill")
    );
}

/// A pre-Ready session snapshot holds its activation reservation through a
/// delayed interception and installs state only after the committed reply.
#[test]
fn pre_ready_session_snapshot_waits_for_commit_before_activation() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "snapshot-owner",
        "configured-snapshot-owner",
        tau_proto::ClientKind::Action,
    );
    connect_snapshot_interceptor(
        &mut h,
        tau_proto::EventName::EXTENSION_SESSION_DISCOVERY_SNAPSHOT_DECLARED,
    );
    h.extensions
        .entries
        .get_mut("snapshot-owner")
        .expect("snapshot owner")
        .state = path_crate_extension::ExtensionState::Handshaking;
    let path = tmp.path().join("startup.md");

    h.handle_extension_event(
        "snapshot-owner",
        TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
            event: Box::new(Event::ExtensionSessionDiscoverySnapshotDeclared(snapshot(
                vec![skill(&path, "startup", None)],
                Vec::new(),
            ))),
            persist: false,
        })),
    )
    .expect("park startup snapshot");
    assert!(h.runtime_io.publication.pending_intercept.is_some());
    assert_eq!(
        h.extensions
            .pending_session_discovery_declarations
            .get("snapshot-owner"),
        Some(&1)
    );
    h.handle_extension_message(
        &crate::test_connection_id("snapshot-owner"),
        TestMessage::Ready(Default::default()),
    )
    .expect("record ready");

    assert_eq!(
        h.extensions.entries["snapshot-owner"].state,
        crate::extension::ExtensionState::Handshaking
    );
    assert_eq!(
        h.extensions
            .pending_session_discovery_declarations
            .get("snapshot-owner"),
        Some(&1)
    );
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("startup")
    );

    h.handle_extension_event(
        "snapshot-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit startup snapshot");

    assert_eq!(
        h.extensions.entries["snapshot-owner"].state,
        crate::extension::ExtensionState::Ready
    );
    assert!(
        !h.extensions
            .pending_session_discovery_declarations
            .contains_key("snapshot-owner")
    );
    assert!(source_committed(&h, "snapshot-owner", |event| matches!(
        event,
        Event::ExtensionSessionDiscoverySnapshotDeclared(snapshot)
            if snapshot.catalog.as_ref().is_some_and(|c| c.skills.iter().any(|skill| skill.name.as_str() == "startup"))
    )));
}

#[test]
fn pre_ready_session_snapshot_keeps_last_valid_replacement() {
    use tau_proto::skill_catalog::CatalogTarget;

    let tmp = TempDir::new().expect("tempdir");
    let valid = snapshot(
        vec![skill(&tmp.path().join("startup.md"), "startup", None)],
        vec![tau_proto::DiscoveryAgentsFile {
            scope: tau_proto::DiscoveryScope::Other,
            display_path: None,
            file_path: tmp.path().join("AGENTS.md"),
            content: "startup instructions".to_owned(),
        }],
    );
    let catalog = valid.catalog.as_ref().expect("startup catalog").id;
    let other = "other".parse::<tau_proto::SessionId>().expect("session id");
    let mut wrong_session = valid.clone();
    wrong_session.session_id = other.clone();
    let mut wrong_catalog = valid.clone();
    wrong_catalog.catalog.as_mut().expect("catalog").target =
        CatalogTarget::Session { session_id: other };
    for (case, replacement, keeps_valid) in [
        ("wrong session", wrong_session, true),
        ("wrong catalog target", wrong_catalog, true),
        ("valid empty", snapshot(vec![], vec![]), false),
    ] {
        let mut h = quiet_provider_harness(tmp.path()).expect("harness");
        let source = crate::test_connection_id("snapshot-owner");
        let sink = connect_ready_configured_extension(
            &mut h,
            source.as_str(),
            "configured-snapshot-owner",
            tau_proto::ClientKind::Action,
        );
        h.extensions.entries.get_mut(&source).expect("owner").state =
            path_crate_extension::ExtensionState::Handshaking;
        for snapshot in [valid.clone(), replacement] {
            h.handle_extension_message(
                &source,
                TestMessage::Emit(tau_proto::Emit {
                    event: Box::new(Event::ExtensionSessionDiscoverySnapshotDeclared(snapshot)),
                    persist: false,
                }),
            )
            .expect("submit startup snapshot");
        }
        h.handle_extension_message(&source, TestMessage::Ready(Default::default()))
            .expect("activate owner");
        assert_eq!(
            h.extensions.entries[&source].state,
            path_crate_extension::ExtensionState::Ready,
            "{case}"
        );
        let discovery = &h.prompt_coordination.context_discovery;
        assert_eq!(
            discovery.skills.contains_key("startup"),
            keeps_valid,
            "{case}"
        );
        assert_eq!(
            discovery
                .agents_files
                .iter()
                .any(|file| file.content == "startup instructions"),
            keeps_valid,
            "{case}"
        );
        let accepted = sink
            .lock()
            .expect("owner sink")
            .iter()
            .filter_map(|frame| match frame.frame {
                HarnessOutputMessage::SkillCatalogAccepted(id) => Some(id),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            accepted,
            if keeps_valid { vec![catalog] } else { vec![] },
            "{case}"
        );
    }
}

/// Agent snapshot replacement and drop remain effect-free until commit and
/// preserve the last committed source snapshot when a later update is dropped.
#[test]
fn agent_snapshot_delayed_replace_and_drop_obey_commit_boundary() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "snapshot-owner",
        "configured-snapshot-owner",
        tau_proto::ClientKind::Core,
    );
    connect_snapshot_interceptor(
        &mut h,
        tau_proto::EventName::EXTENSION_AGENT_DISCOVERY_SNAPSHOT_DECLARED,
    );
    let agent_id = tau_proto::AgentId::parse("snapshot-agent").expect("agent");
    let initialization_id =
        tau_proto::AgentInitializationId::parse("init").expect("test identifier must be valid");
    h.prompt_coordination
        .context_discovery
        .pending_agents
        .insert(
            agent_id.clone(),
            AgentDiscovery {
                user_generation: 0,
                user_refresh_revision: None,
                revision: 0,
                publishing_revision: None,
                retained_install: None,
                pre_binding_mutations: Default::default(),
                superseded_refreshes: Vec::new(),
                agent_sources: Default::default(),
                catalog_ids: HashMap::new(),
                workdir_sources: HashMap::new(),
                initialization_id: initialization_id.clone(),
                skill_candidates: Default::default(),
                skills: Default::default(),
                agents_files: Vec::new(),
                waiting_on: [crate::test_connection_id("snapshot-owner")]
                    .into_iter()
                    .collect(),
            },
        );
    let original = tmp.path().join("original.md");
    let replacement = tmp.path().join("replacement.md");
    let event = |candidate| {
        Event::ExtensionAgentDiscoverySnapshotDeclared(skill_fixture::agent(
            tau_proto::ExtensionAgentDiscoverySnapshotDeclared {
                catalog: None,
                workdir_binding: None,
                refresh_id: None,
                discovery_error: None,
                frontmatter_diagnostics: Vec::new(),
                session_id: "s1"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                agent_id: agent_id.clone(),
                agent_initialization_id: initialization_id.clone(),
                skills: candidate,
                agents_files: Vec::new(),
            },
            None,
        ))
    };

    h.handle_extension_event_inner(
        &crate::test_connection_id("snapshot-owner"),
        event(vec![skill(&original, "original", None)]),
    )
    .expect("park original");
    assert!(
        h.prompt_coordination.context_discovery.pending_agents[&agent_id]
            .skills
            .is_empty()
    );
    h.handle_extension_event(
        "snapshot-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(event(vec![skill(
                &replacement,
                "replacement",
                None,
            )])))),
        })),
    )
    .expect("commit replacement");
    assert!(
        h.prompt_coordination.context_discovery.pending_agents[&agent_id]
            .skills
            .contains_key("replacement")
    );

    h.handle_extension_event_inner(
        &crate::test_connection_id("snapshot-owner"),
        event(Vec::new()),
    )
    .expect("park clear");
    h.handle_extension_event(
        "snapshot-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Drop,
        })),
    )
    .expect("drop clear");
    assert!(
        h.prompt_coordination.context_discovery.pending_agents[&agent_id]
            .skills
            .contains_key("replacement")
    );
}

/// Disconnecting a configured publisher while its snapshot is parked makes
/// the eventual old-generation commit observational and clears its source.
#[test]
fn disconnected_snapshot_generation_cannot_mutate_discovery() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "old-generation",
        "configured-snapshot-owner",
        tau_proto::ClientKind::Tool,
    );
    connect_snapshot_interceptor(
        &mut h,
        tau_proto::EventName::EXTENSION_SESSION_DISCOVERY_SNAPSHOT_DECLARED,
    );
    let stale = tmp.path().join("stale.md");
    h.handle_extension_event_inner(
        &crate::test_connection_id("old-generation"),
        Event::ExtensionSessionDiscoverySnapshotDeclared(snapshot(
            vec![skill(&stale, "stale", None)],
            Vec::new(),
        )),
    )
    .expect("park stale snapshot");

    h.handle_disconnect(&crate::test_connection_id("old-generation"));
    connect_ready_configured_extension(
        &mut h,
        "new-generation",
        "configured-snapshot-owner",
        tau_proto::ClientKind::Tool,
    );
    h.handle_extension_event(
        "snapshot-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit stale snapshot");

    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("stale")
    );
}

/// Unloading an agent while its configured snapshot is parked prevents the
/// eventual committed observation from recreating pending discovery state.
#[test]
fn unloaded_agent_cannot_be_recreated_by_parked_snapshot() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "snapshot-owner",
        "configured-snapshot-owner",
        tau_proto::ClientKind::Tool,
    );
    h.handle_extension_message(
        &crate::test_connection_id("snapshot-owner"),
        subscribe_history_and_live(vec![EventSelector::Exact(
            tau_proto::EventName::SESSION_AGENT_LOADED,
        )]),
    )
    .expect("subscribe to agent loads");
    h.handle_extension_event_inner(
        &crate::test_connection_id("snapshot-owner"),
        Event::ExtensionContextProviderRegister(tau_proto::ExtensionContextProviderRegister {}),
    )
    .expect("register context provider");
    connect_snapshot_interceptor(
        &mut h,
        tau_proto::EventName::EXTENSION_AGENT_DISCOVERY_SNAPSHOT_DECLARED,
    );
    let cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let agent_id = durable_agent_id_for_conversation(&h, &cid);
    h.ensure_loaded_agent_for_agent(&cid, &agent_id);
    let initialization_id = h.prompt_coordination.context_discovery.pending_agents[&agent_id]
        .initialization_id
        .clone();
    let path = tmp.path().join("unloaded.md");
    h.handle_extension_event_inner(
        &crate::test_connection_id("snapshot-owner"),
        Event::ExtensionAgentDiscoverySnapshotDeclared(skill_fixture::agent(
            tau_proto::ExtensionAgentDiscoverySnapshotDeclared {
                catalog: None,
                workdir_binding: None,
                refresh_id: None,
                discovery_error: None,
                frontmatter_diagnostics: Vec::new(),
                session_id: "s1"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                agent_id: agent_id.clone(),
                agent_initialization_id: initialization_id,
                skills: vec![skill(&path, "unloaded", None)],
                agents_files: Vec::new(),
            },
            None,
        )),
    )
    .expect("park agent snapshot");
    let unloaded = Event::SessionAgentUnloaded(tau_proto::SessionAgentUnloaded {
        session_id: "s1"
            .parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        agent_id: agent_id.clone(),
    });
    h.react_to_committed_event(None, &unloaded, None, Some(Instant::now()), false, None);
    assert!(
        !h.prompt_coordination
            .context_discovery
            .pending_agents
            .contains_key(&agent_id)
    );

    h.handle_extension_event(
        "snapshot-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(None),
        })),
    )
    .expect("commit snapshot after unload");
    assert!(
        !h.prompt_coordination
            .context_discovery
            .pending_agents
            .contains_key(&agent_id)
    );
    assert!(
        !h.prompt_coordination
            .context_discovery
            .frozen_agents
            .contains_key(&agent_id)
    );
}

/// An oversized pre-Ready replacement fails activation accounting and releases
/// the session-discovery reservation without exposing snapshot state.
#[test]
fn oversized_startup_snapshot_replacement_fails_activation() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    h.extensions.initial_tool_preflight_complete = false;
    connect_ready_configured_extension(
        &mut h,
        "snapshot-owner",
        "configured-snapshot-owner",
        tau_proto::ClientKind::Tool,
    );
    connect_snapshot_interceptor(
        &mut h,
        tau_proto::EventName::EXTENSION_SESSION_DISCOVERY_SNAPSHOT_DECLARED,
    );
    h.extensions
        .entries
        .get_mut("snapshot-owner")
        .expect("snapshot owner")
        .state = path_crate_extension::ExtensionState::Handshaking;
    let path = tmp.path().join("small.md");
    h.handle_extension_event(
        "snapshot-owner",
        TestProtocolItem::Message(TestMessage::Emit(tau_proto::Emit {
            event: Box::new(Event::ExtensionSessionDiscoverySnapshotDeclared(snapshot(
                vec![skill(&path, "small", None)],
                Vec::new(),
            ))),
            persist: false,
        })),
    )
    .expect("park startup snapshot");
    let mut oversized = snapshot(Vec::new(), Vec::new());
    oversized.agents_files.push(tau_proto::DiscoveryAgentsFile {
        scope: tau_proto::DiscoveryScope::Other,
        display_path: None,
        file_path: tmp.path().join("AGENTS.md"),
        content: "x".repeat(crate::harness::MAX_EXTENSION_ACTIVATION_BYTES),
    });

    let result = h.handle_extension_event(
        "snapshot-interceptor",
        TestProtocolItem::Message(TestMessage::InterceptReply(InterceptReply {
            action: InterceptAction::Pass(Some(Box::new(
                Event::ExtensionSessionDiscoverySnapshotDeclared(oversized),
            ))),
        })),
    );
    assert!(
        result
            .as_ref()
            .is_err_and(|error| error.to_string().contains("activation staging exceeds"))
            || h.extensions.entries["snapshot-owner"].state
                == crate::extension::ExtensionState::Disconnected
    );
    assert!(
        !h.extensions
            .pending_session_discovery_declarations
            .contains_key("snapshot-owner")
    );
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("small")
    );
}

/// Two simultaneous initializations retain independent snapshot/ready
/// correlation; duplicate snapshots replace in place and a snapshot arriving
/// after readiness cannot reopen or mutate a finalized initialization.
#[test]
fn concurrent_agents_isolate_duplicate_and_ready_before_snapshot() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "snapshot-owner",
        "configured-snapshot-owner",
        tau_proto::ClientKind::Tool,
    );
    h.handle_extension_message(
        &crate::test_connection_id("snapshot-owner"),
        subscribe_history_and_live(vec![EventSelector::Exact(
            tau_proto::EventName::SESSION_AGENT_LOADED,
        )]),
    )
    .expect("subscribe to agent loads");
    h.handle_extension_event(
        "snapshot-owner",
        TestProtocolItem::Event(Event::ExtensionContextProviderRegister(
            tau_proto::ExtensionContextProviderRegister {},
        )),
    )
    .expect("register context provider");
    assert!(
        h.prompt_coordination
            .context_discovery
            .agent_context_providers
            .contains(
                &tau_proto::ConnectionId::parse("snapshot-owner")
                    .expect("test connection id must satisfy the identifier grammar")
            )
    );
    let first_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let second_cid = h.create_durable_user_agent(
        h.session_runtime.current_session_id.clone(),
        &h.config.selected_role.clone(),
    );
    let first = durable_agent_id_for_conversation(&h, &first_cid);
    let second = durable_agent_id_for_conversation(&h, &second_cid);
    h.ensure_loaded_agent_for_agent(&first_cid, &first);
    h.ensure_loaded_agent_for_agent(&second_cid, &second);
    let first_init = h.prompt_coordination.context_discovery.pending_agents[&first]
        .initialization_id
        .clone();
    let second_init = h.prompt_coordination.context_discovery.pending_agents[&second]
        .initialization_id
        .clone();
    let first_path = tmp.path().join("first.md");
    let late_path = tmp.path().join("late.md");
    let event = |agent_id: tau_proto::AgentId,
                 initialization_id: tau_proto::AgentInitializationId,
                 skills| {
        Event::ExtensionAgentDiscoverySnapshotDeclared(skill_fixture::agent(
            tau_proto::ExtensionAgentDiscoverySnapshotDeclared {
                catalog: None,
                workdir_binding: None,
                refresh_id: None,
                discovery_error: None,
                frontmatter_diagnostics: Vec::new(),
                session_id: "s1"
                    .parse::<tau_proto::SessionId>()
                    .expect("known-safe SessionId must be valid"),
                agent_id,
                agent_initialization_id: initialization_id,
                skills,
                agents_files: Vec::new(),
            },
            None,
        ))
    };
    let ready = |agent_id, agent_initialization_id| {
        Event::ExtensionContextReady(tau_proto::ExtensionContextReady {
            session_id: "s1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
            agent_id,
            agent_initialization_id,
        })
    };

    for _ in 0..2 {
        h.handle_extension_event_inner(
            &crate::test_connection_id("snapshot-owner"),
            event(
                first.clone(),
                first_init.clone(),
                vec![skill(&first_path, "first", None)],
            ),
        )
        .expect("publish duplicate first snapshot");
    }
    h.handle_extension_event_inner(
        &crate::test_connection_id("snapshot-owner"),
        ready(first.clone(), first_init.clone()),
    )
    .expect("finalize first");
    h.handle_extension_event_inner(
        &crate::test_connection_id("snapshot-owner"),
        ready(second.clone(), second_init.clone()),
    )
    .expect("finalize second before snapshot");
    h.handle_extension_event_inner(
        &crate::test_connection_id("snapshot-owner"),
        event(
            second.clone(),
            second_init,
            vec![skill(&late_path, "late", None)],
        ),
    )
    .expect("publish late second snapshot");

    assert!(
        h.prompt_coordination.context_discovery.frozen_agents[&first]
            .skills
            .contains_key("first")
    );
    assert!(
        !h.prompt_coordination.context_discovery.frozen_agents[&second]
            .skills
            .contains_key("late")
    );
    assert!(
        !h.prompt_coordination
            .context_discovery
            .pending_agents
            .contains_key(&first)
    );
    assert!(
        !h.prompt_coordination
            .context_discovery
            .pending_agents
            .contains_key(&second)
    );
}

/// Configured publication enforces item, aggregate decoded-byte, and
/// per-AGENTS-file bounds while atomically accepting valid siblings.
#[test]
fn configured_snapshot_omits_items_beyond_all_discovery_bounds() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "snapshot-owner",
        "configured-snapshot-owner",
        tau_proto::ClientKind::Action,
    );
    let item_path = tmp.path().join("item.md");
    let template = skill(&item_path, "item-0", None);
    let skills = (0..crate::harness::MAX_DISCOVERY_SNAPSHOT_ITEMS + 1)
        .map(|index| {
            let mut candidate = template.clone();
            candidate.name = format!("item-{index}").into();
            candidate.description = format!("item {index}");
            candidate
        })
        .collect();
    let notices_before = h.runtime_io.replayable_harness_notices.len();
    h.handle_extension_event_inner(
        &crate::test_connection_id("snapshot-owner"),
        Event::ExtensionSessionDiscoverySnapshotDeclared(snapshot(skills, Vec::new())),
    )
    .expect("publish item-bounded snapshot");
    assert!(
        h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("item-8191")
    );
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("item-8192")
    );
    assert_eq!(
        h.runtime_io.replayable_harness_notices.len() - notices_before,
        1,
        "all excess items must share one aggregate truncation notice"
    );

    let oversized_path = tmp.path().join("oversized-description.md");
    let accepted_path = tmp.path().join("accepted-after-bytes.md");
    let mut oversized = skill(&oversized_path, "oversized-description", None);
    oversized.description = "x".repeat(crate::harness::MAX_DISCOVERY_SNAPSHOT_BYTES + 1);
    h.handle_extension_event_inner(
        &crate::test_connection_id("snapshot-owner"),
        Event::ExtensionSessionDiscoverySnapshotDeclared(snapshot(
            vec![
                oversized,
                skill(&accepted_path, "accepted-after-bytes", None),
            ],
            Vec::new(),
        )),
    )
    .expect("publish byte-bounded snapshot");
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("oversized-description")
    );
    assert!(
        !h.prompt_coordination
            .context_discovery
            .skills
            .contains_key("accepted-after-bytes")
    );

    let oversized_agents = tmp.path().join("AGENTS.local.md");
    let accepted_agents = tmp.path().join("AGENTS.md");
    h.handle_extension_event_inner(
        &crate::test_connection_id("snapshot-owner"),
        Event::ExtensionSessionDiscoverySnapshotDeclared(snapshot(
            Vec::new(),
            vec![
                tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::Other,
                    display_path: None,
                    file_path: oversized_agents,
                    content: "x".repeat(super::super::super::MAX_DISCOVERY_AGENTS_FILE_BYTES + 1),
                },
                tau_proto::DiscoveryAgentsFile {
                    scope: tau_proto::DiscoveryScope::Other,
                    display_path: None,
                    file_path: accepted_agents,
                    content: "accepted".to_owned(),
                },
            ],
        )),
    )
    .expect("publish AGENTS-size-bounded snapshot");
    assert_eq!(
        h.prompt_coordination.context_discovery.agents_files.len(),
        1
    );
    assert_eq!(
        h.prompt_coordination.context_discovery.agents_files[0].content,
        "accepted"
    );
}

/// Filling the aggregate byte budget cannot prevent raw-item accounting from
/// reaching the traversal cap or produce diagnostics for the entire frame tail.
#[test]
fn byte_full_snapshot_still_stops_at_raw_item_limit() {
    let tmp = TempDir::new().expect("tempdir");
    let mut h = quiet_provider_harness(tmp.path()).expect("harness");
    connect_ready_configured_extension(
        &mut h,
        "snapshot-owner",
        "configured-snapshot-owner",
        tau_proto::ClientKind::Action,
    );
    let path = tmp.path().join("byte-fill.md");
    let mut byte_fill = skill(&path, "byte-fill", None);
    byte_fill.description = "x".repeat(crate::harness::MAX_DISCOVERY_SNAPSHOT_BYTES - 1024);
    let template = skill(&path, "tail-0", None);
    let mut skills = Vec::with_capacity(crate::harness::MAX_DISCOVERY_SNAPSHOT_ITEMS + 10_000);
    skills.push(byte_fill);
    skills.extend(
        (0..crate::harness::MAX_DISCOVERY_SNAPSHOT_ITEMS + 10_000).map(|index| {
            let mut candidate = template.clone();
            candidate.name = format!("tail-{index}").into();
            candidate
        }),
    );
    let notices_before = h.runtime_io.replayable_harness_notices.len();

    h.handle_extension_event_inner(
        &crate::test_connection_id("snapshot-owner"),
        Event::ExtensionSessionDiscoverySnapshotDeclared(snapshot(skills, Vec::new())),
    )
    .expect("publish byte-full snapshot");

    assert!(
        h.runtime_io.replayable_harness_notices.len() - notices_before
            <= super::super::super::MAX_DISCOVERY_SNAPSHOT_ITEMS + 1,
        "validation must inspect only the raw-item cap and one aggregate tail"
    );
}
