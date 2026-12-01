//! Prompt-free canonical main creation through the production serve CLI.

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tau_core::{AgentStore, SessionStore};

use super::*;

#[test]
fn deterministic_serve_main_is_promptless_opt_in_and_retained()
-> Result<(), Box<dyn std::error::Error>> {
    const SESSION: &str = "deterministic-e2e-session";
    let scenario = ScenarioV2::new(
        "serve-main",
        vec![ScenarioLaneV2 {
            ctx_id: "unexpected".to_owned(),
            actions: vec![ScenarioActionV2::Text {
                user_text: "no prompt should arrive".to_owned(),
                response: "unexpected inference".to_owned(),
            }],
        }],
    );
    let fixture =
        DeterministicFixture::new_session_message("serve-main", &scenario, FAKE_PROVIDER)?;
    let config_dir = fixture.root().join("xdg-config/tau");
    let state_dir = fixture.root().join("xdg-state/tau");
    std::fs::create_dir_all(&config_dir)?;
    let config_path = config_dir.join("harness.yaml");
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.config_dir().join("harness.yaml"))?)?;
    let main_role = &mut config["agents"]["role_groups"]["e2e"]["roles"]["deterministic-main"];
    main_role["main_priority"] = serde_json::json!(10);
    std::fs::write(&config_path, serde_json::to_vec_pretty(&config)?)?;

    let socket = fixture
        .runtime_dir()
        .join("tau/harnesses/sockets")
        .join(blake3::hash(SESSION.as_bytes()).to_hex().to_string())
        .with_extension("sock");
    let serve = || spawn_serve(&fixture, &socket, SESSION, cli(&fixture));
    let stop = |daemon: DaemonGuard| -> Result<(), Box<dyn std::error::Error>> {
        kill(Pid::from_raw(daemon.pid().try_into()?), Signal::SIGTERM)?;
        daemon.finish()?;
        Ok(())
    };

    // The passive peer only observes; it never sends UI ensure/create or peer
    // work. Missing config must leave a fresh service mainless.
    let daemon = serve()?;
    assert_eq!(observe_main(&socket, SESSION, false)?, None);
    stop(daemon)?;
    let sessions = SessionStore::open_lazy(state_dir.join("sessions"))?;
    assert!(
        sessions
            .session_events(SESSION)?
            .iter()
            .all(|record| { !matches!(record.event, Event::SessionAgentLoaded(_)) })
    );
    drop(sessions);

    config["create_main_on_serve"] = serde_json::json!(true);
    std::fs::write(&config_path, serde_json::to_vec_pretty(&config)?)?;
    let daemon = serve()?;
    let main =
        observe_main(&socket, SESSION, true)?.expect("serve should establish canonical main");
    stop(daemon)?;

    // Change which role would win for an unbound session.
    config["agents"]["role_groups"]["e2e"]["roles"]["deterministic-worker"]["main_priority"] =
        serde_json::json!(0);
    std::fs::write(&config_path, serde_json::to_vec_pretty(&config)?)?;
    let daemon = serve()?;
    assert_eq!(observe_main(&socket, SESSION, true)?.as_ref(), Some(&main));
    stop(daemon)?;

    // Creating on fresh serve also works without a pre-existing journal.
    let fresh = "serve-main-fresh";
    let fresh_socket = socket.with_file_name(format!("{}.sock", blake3::hash(fresh.as_bytes())));
    let daemon = spawn_serve(&fixture, &fresh_socket, fresh, cli(&fixture))?;
    let fresh_main =
        observe_main(&fresh_socket, fresh, true)?.expect("fresh service should establish main");
    stop(daemon)?;

    let sessions = SessionStore::open_lazy(state_dir.join("sessions"))?;
    let agents = AgentStore::open_lazy(state_dir.join("agents"))?;
    for (session, main, role) in [
        (SESSION, main, "deterministic-main"),
        (fresh, fresh_main, "deterministic-worker"),
    ] {
        let membership: Vec<_> = sessions
            .session_events(session)?
            .into_iter()
            .filter_map(|record| match record.event {
                Event::SessionAgentLoaded(loaded) => Some((loaded.agent_id, loaded.main)),
                _ => None,
            })
            .collect();
        assert_eq!(membership, [(main.clone(), true)]);
        let events = agents.agent_events(main.as_str())?;
        assert!(events.iter().any(|record| matches!(
            &record.event,
            Event::AgentStarted(started) if started.role == role
        )));
        assert!(events.iter().all(|record| !matches!(
            record.event,
            Event::AgentPromptCreated(_)
                | Event::AgentPromptSubmitted(_)
                | Event::AgentOuterTurnStarted(_)
                | Event::AgentInferenceDispatchStarted(_)
                | Event::ProviderPromptSubmitted(_)
        )));
    }
    let trace = fixture.trace()?;
    assert!(
        trace
            .lines()
            .all(|line| line == "scenario=serve-main configured"),
        "{trace}"
    );
    // This scenario deliberately has no consumed actions.
    fixture.acknowledge_expected_failure();
    Ok(())
}

/// A single service-owned YAML file bypasses discovery for both foreground
/// serve and a spawned harness, without moving session state.
#[test]
fn deterministic_explicit_harness_config_file() -> Result<(), Box<dyn std::error::Error>> {
    const SESSION: &str = "explicit-miko-config";
    let scenario = ScenarioV2::new(
        "explicit-miko-config",
        vec![ScenarioLaneV2 {
            ctx_id: "unexpected".to_owned(),
            actions: vec![ScenarioActionV2::Text {
                user_text: "no prompt should arrive".to_owned(),
                response: "unexpected inference".to_owned(),
            }],
        }],
    );
    let fixture = DeterministicFixture::new_session_message(SESSION, &scenario, FAKE_PROVIDER)?;
    let ambient = fixture.root().join("xdg-config/tau");
    let drop_ins = ambient.join("harness.d");
    std::fs::create_dir_all(&drop_ins)?;
    std::fs::write(ambient.join("harness.yaml"), "not valid: [")?;
    std::fs::write(drop_ins.join("hard-error.yaml"), "also not valid: [")?;
    std::fs::create_dir(fixture.root().join("miko"))?;
    std::fs::write(fixture.root().join("miko/invalid.yaml"), "not valid: [")?;
    let mut config: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture.config_dir().join("harness.yaml"))?)?;
    let roles = &mut config["agents"]["role_groups"]["e2e"]["roles"];
    roles["deterministic-main"]["main_priority"] = serde_json::json!(10);
    roles["deterministic-worker"]["main_priority"] = serde_json::json!(10);
    config["default_profile"] = serde_json::json!("unavailable-file-default");
    config["create_main_on_serve"] = serde_json::json!(false);
    std::fs::write(
        fixture.root().join("miko/harness.yaml"),
        serde_json::to_vec_pretty(&config)?,
    )?;

    for path in ["miko/missing.yaml", "miko", "miko/invalid.yaml"] {
        let failure = cli(&fixture)
            .current_dir(fixture.root())
            .args(["--harness-config-file", path, "serve", "--create"])
            .output()?;
        let stderr = String::from_utf8_lossy(&failure.stderr);
        assert!(
            !failure.status.success() && stderr.contains(path),
            "{stderr}"
        );
    }
    for (args, conflicting_flag) in [
        (&["--version"][..], "--version"),
        (&["serve", "--create", "--version"][..], "--version"),
        (
            &["--profile", "invalid", "serve", "--create"][..],
            "--profile",
        ),
    ] {
        let failure = cli(&fixture)
            .current_dir(fixture.root())
            .args(["--harness-config-file", "miko/harness.yaml"])
            .args(args)
            .output()?;
        let stderr = String::from_utf8_lossy(&failure.stderr);
        assert!(
            !failure.status.success()
                && stderr.contains("--harness-config-file")
                && stderr.contains(conflicting_flag),
            "{stderr}"
        );
    }

    let explicit_cli = || {
        let mut command = cli(&fixture);
        command
            .current_dir(fixture.root())
            .env("TAU_PROFILE", "unavailable-ambient-profile")
            .args([
                "--harness-config-file",
                "miko/harness.yaml",
                "--disable-role",
                "deterministic-worker",
                "--harness-config=create_main_on_serve=true",
            ]);
        command
    };
    let socket = fixture
        .runtime_dir()
        .join("tau/harnesses/sockets")
        .join(format!("{}.sock", blake3::hash(SESSION.as_bytes())));
    let daemon = spawn_serve(&fixture, &socket, SESSION, explicit_cli())?;
    let main = observe_main(&socket, SESSION, true)?.expect("explicit config should create main");
    kill(Pid::from_raw(daemon.pid().try_into()?), Signal::SIGTERM)?;
    daemon.finish()?;
    let agents = AgentStore::open_lazy(fixture.root().join("xdg-state/tau/agents"))?;
    let events = agents.agent_events(main.as_str())?;
    assert!(events.iter().any(|record| matches!(
        &record.event,
        Event::AgentStarted(started) if started.role == "deterministic-main"
    )));
    assert!(!events.iter().any(|record| matches!(
        record.event,
        Event::AgentPromptSubmitted(_) | Event::AgentInferenceDispatchStarted(_)
    )));

    // The preview spawns the ordinary harness child in a different directory.
    // The child needs both the original absolute file and the role override.
    let preview = explicit_cli()
        .args([
            "--role",
            "deterministic-main",
            "dev",
            "print-skills",
            "--workdir",
            "miko",
        ])
        .output()?;
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    fixture.acknowledge_expected_failure();
    Ok(())
}

/// Reports canonical main from passive live/replay observation, without
/// issuing demand. Membership publication can follow daemon readiness.
fn observe_main(
    socket: &std::path::Path,
    session: &str,
    expected: bool,
) -> Result<Option<AgentId>, Box<dyn std::error::Error>> {
    let mut peer = connect_session_ui(socket, &[], Some(session.parse()?))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match recv_observed_before(&mut peer, deadline)?.event {
            Event::SessionReplayComplete(complete) => {
                assert_eq!(complete.error, None);
                if complete.main_agent_id.is_some() || !expected {
                    return Ok(complete.main_agent_id);
                }
            }
            Event::SessionAgentLoaded(loaded) if loaded.main => return Ok(Some(loaded.agent_id)),
            _ => {}
        }
    }
}
