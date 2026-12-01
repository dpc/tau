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
    let serve = || spawn_serve(&fixture, &socket, SESSION);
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
    let daemon = spawn_serve(&fixture, &fresh_socket, fresh)?;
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
