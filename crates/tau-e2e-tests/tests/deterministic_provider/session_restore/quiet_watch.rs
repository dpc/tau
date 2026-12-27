//! Quiet watch turns between a delegated coordinator and its worker.

use tau_e2e_tests::{
    DeterministicFixture, DurableSessionSnapshot, ScenarioActionV2, ScenarioLaneV2, ScenarioV2,
    WatchNotificationV2,
};
use tau_proto::{AgentMessageKind, AgentWorkStatusPhase, Event, ProviderStopReason};

use super::{
    FAKE_PROVIDER, SESSION, SessionRestoreObserver, disconnect_ui, matched_action_count,
    spawn_daemon,
};

const TASK: &str = "delegate to the coordinator";
const COORDINATE: &str = "coordinate the worker";
const WORK: &str = "report routine progress, then await the final input";
const ROUTINE: &str = "worker started the requested work";
const FINAL_INPUT: &str = "finish the task now";
const WORKER_DONE: &str = "worker delivered the result";
const COORDINATOR_DONE: &str = "coordinator delivered the result";
const OBSERVED: &str = "observer received the result";

fn scenario() -> ScenarioV2 {
    let watch = |content: &str, response: &str, direct_prompt| {
        let notification = WatchNotificationV2::Response {
            content: content.to_owned(),
        };
        ScenarioActionV2::WatchNotifications {
            notifications: if direct_prompt {
                vec![WatchNotificationV2::Prompt, notification]
            } else {
                vec![notification]
            },
            response: response.to_owned(),
        }
    };
    let start = |user_text: &str, call_id: &str, prompt: &str, role: &str, response: &str| {
        vec![
            ScenarioActionV2::AgentStartCall {
                user_text: user_text.to_owned(),
                call_id: call_id.into(),
                prompt: prompt.to_owned(),
                role: role.to_owned(),
            },
            ScenarioActionV2::AgentStartResult {
                user_text: user_text.to_owned(),
                call_id: call_id.into(),
                response: response.to_owned(),
            },
        ]
    };
    let mut main = start(
        TASK,
        "start-coordinator",
        COORDINATE,
        "deterministic-coordinator",
        "coordinator started",
    );
    main.push(watch(COORDINATOR_DONE, OBSERVED, false));
    let mut coordinator = start(
        COORDINATE,
        "start-worker",
        WORK,
        "deterministic-worker",
        "tau-status: waiting - Waiting for worker",
    );
    coordinator.extend([
        watch(ROUTINE, "", false),
        watch(WORKER_DONE, COORDINATOR_DONE, true),
    ]);
    ScenarioV2::new(
        "quiet-watch-turn",
        [
            ("quiet-main", main),
            ("quiet-coordinator", coordinator),
            (
                "quiet-worker",
                vec![
                    ScenarioActionV2::Text {
                        user_text: WORK.to_owned(),
                        response: ROUTINE.to_owned(),
                    },
                    ScenarioActionV2::Text {
                        user_text: FINAL_INPUT.to_owned(),
                        response: WORKER_DONE.to_owned(),
                    },
                ],
            ),
        ]
        .into_iter()
        .map(|(ctx_id, actions)| ScenarioLaneV2 {
            ctx_id: ctx_id.to_owned(),
            actions,
        })
        .collect(),
    )
}

/// The routine update settles a Waiting coordinator without another request,
/// status report, or response to its watching parent. Substantive work still
/// travels both watch edges.
#[test]
fn waiting_coordinator_yields_quietly_on_routine_watch_update()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = DeterministicFixture::new_quiet_watch("quiet_watch", &scenario(), FAKE_PROVIDER)?;
    let socket = fixture.socket_path("quiet-watch");
    let daemon = spawn_daemon(&fixture, &socket, tau_harness::SessionLaunchStatus::New);
    let mut observer = SessionRestoreObserver::connect(&socket)?;
    let main = observer.create_idle_main()?;
    observer.submit(&main, "quiet-main", TASK)?;
    let coordinator = observer.wait_for_agent_role("deterministic-coordinator")?;
    let worker = observer.wait_for_agent_role("deterministic-worker")?;
    observer.recv_until(|observed| {
        matches!(
            &observed.event,
            Event::ProviderResponseFinished(response)
                if response.agent_id == coordinator
                    && response.stop_reason == ProviderStopReason::EndTurn
                    && response.output_items.is_empty()
                    && response.accepted_trailer_text.is_empty()
        )
    })?;
    observer.wait_for_agent_idle_after(&coordinator, observer.events.len())?;
    assert!(
        observer
            .events
            .iter()
            .rev()
            .find_map(|observed| match &observed.event {
                Event::AgentStatsUpdated(stats) if stats.agent_id == coordinator =>
                    Some(stats.work_status.phase()),
                _ => None,
            })
            == Some(AgentWorkStatusPhase::Waiting)
    );
    assert_eq!(matched_action_count(&fixture)?, 6);

    let before_completion = observer.events.len();
    observer.submit(&worker, "quiet-worker", FINAL_INPUT)?;
    observer.wait_for_agent_marker(&main, OBSERVED, before_completion)?;
    observer.wait_for_agent_idle_after(&main, before_completion)?;
    disconnect_ui(&mut observer.peer)?;
    daemon.finish()?;
    fixture.assert_consumed()?;

    let snapshot = DurableSessionSnapshot::load(fixture.harness_state_dir(), &SESSION.parse()?)?;
    let main_events = &snapshot.agent_events[&main];
    let watched_responses = main_events
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentMessageReceived(message)
                if message.kind == AgentMessageKind::WatchResponse
                    && message.sender_id == coordinator =>
            {
                Some(message.message.body())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(watched_responses, [COORDINATOR_DONE]);
    let status_reports = main_events
        .iter()
        .filter_map(|record| match &record.event {
            Event::AgentMessageReceived(message) if message.sender_id == coordinator => message
                .watch_work_status
                .as_ref()
                .filter(|status| !status.initial),
            _ => None,
        })
        .map(|status| status.work_status.phase())
        .collect::<Vec<_>>();
    assert_eq!(status_reports, [AgentWorkStatusPhase::Waiting]);
    Ok(())
}
