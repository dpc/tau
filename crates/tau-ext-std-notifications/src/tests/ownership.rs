//! Exercise exact replay/live dispatch with explicit timer ticks, independent
//! of reader scheduling.
use tau_proto::AgentRuntimeState::{Idle, Running};

use super::*;

struct Script {
    /// Real subscription dispatch with timer progression controlled by the
    /// test.
    runtime: ManualExtensionRuntime<NotificationLoop>,
    /// Protocol frames drained at EOF.
    output: SharedWriter,
}

impl Script {
    fn new(config: serde_json::Value) -> Self {
        let output = SharedWriter::default();
        let mut runtime = TauExtensionRunner::new(StdNotificationsExtension)
            .start_manual_loop(
                Cursor::new(with_initial_configure(vec![])),
                output.clone(),
                NotificationLoop::new(Duration::ZERO),
            )
            .expect("start notification runtime");
        runtime
            .dispatch_one(configure_frame(tau_proto::json_to_cbor(&config)))
            .expect("configure");
        Self { runtime, output }
    }

    fn live(&mut self, events: impl IntoIterator<Item = Event>) {
        for event in events {
            self.runtime
                .dispatch_one(HarnessOutputMessage::deliver(event))
                .expect("dispatch live event");
        }
    }

    fn replay(&mut self, events: impl IntoIterator<Item = Event>) {
        for event in events {
            self.runtime
                .dispatch_one(HarnessOutputMessage::deliver_replay(
                    tau_proto::UnixMicros::new(1),
                    event,
                ))
                .expect("restore event");
        }
    }

    fn tick(&mut self, timeout: Duration) {
        let handle = self.runtime.handle();
        self.runtime
            .state_mut()
            .process_timeout(&handle, timeout)
            .expect("process deadline");
    }

    fn finish(self) -> Vec<String> {
        NotificationLoop::run(self.runtime, Duration::ZERO).expect("drain through EOF");
        let mut reader = EventReader::new(Cursor::new(self.output.bytes()));
        let mut output = vec![];
        while let Some(event) = reader.read_event().expect("read event") {
            match event {
                Event::Osc1337SetUserVar(osc) => output.push(osc.value),
                Event::StartAgentRequest(query) => output.push(query.instruction),
                other => panic!("unexpected event {other:?}"),
            }
        }
        output
    }
}

fn hook(summary: bool) -> serde_json::Value {
    serde_json::json!({
        "delay_seconds": 0, "agent_summary": summary,
        "osc1337": {"key": TEXT_VAR_NAME, "value": "{{hook}}:{{agent.name}}:{{turn.user_prompt}}:{{turn.agent_response}}"}
    })
}

fn answer(agent: &str, prompt: &str, text: &str) -> Event {
    Event::ProviderResponseFinished(assistant_finished_response_for_agent(
        agent,
        prompt,
        text,
        PromptOriginator::User,
    ))
}

#[test]
fn catch_up_restores_only_lifecycle_and_excludes_previous_generation() {
    let mut script = Script::new(serde_json::json!({"agent_idle_all": [hook(false)]}));
    script.replay([
        session_started("s1"),
        session_agent_loaded("s1", "main"),
        agent_state("main", Running),
        agent_state("main", Idle),
        session_agent_loaded("s1", "summary"),
        extension_agent("summary", "test-extension"),
        agent_state("summary", Running),
        session_agent_loaded("s1", "worker"),
        extension_agent("worker", "another-extension"),
        Event::AgentDisplayNameSet(tau_proto::AgentDisplayNameSet {
            agent_id: tau_proto::AgentId::parse("worker").expect("worker id"),
            display_name: "Renamed".into(),
        }),
        agent_state("worker", Running),
    ]);
    script.tick(Duration::ZERO);
    script.live([
        session_agent_loaded("s1", "main"),
        agent_state("main", Running),
        agent_state("main", Idle),
    ]);
    script.tick(Duration::ZERO);
    script.live([agent_state("worker", Idle), agent_state("worker", Idle)]);
    assert_eq!(script.finish(), ["agent_idle_all:Renamed::"]);
}

#[test]
fn late_summary_creation_neither_cancels_nor_rearms_real_idle() {
    for timeout in [Duration::ZERO, Duration::from_secs(60)] {
        let mut script = Script::new(serde_json::json!({"agent_idle_all": [hook(true)]}));
        script.live([
            session_started("s1"),
            session_agent_loaded("s1", "main"),
            agent_state("main", Running),
            agent_state("main", Idle),
        ]);
        script.tick(timeout);
        if timeout.is_zero() {
            script.tick(timeout);
        }
        // The first request has either timed out or is retired by resumed work.
        script.live([
            agent_state("main", Running),
            agent_state("main", Idle),
            extension_agent("late", "test-extension"),
            session_agent_loaded("s1", "late"),
            agent_state("late", Running),
        ]);
        script.tick(Duration::ZERO);
        script.tick(Duration::ZERO);
        script.live([
            agent_state("late", Idle),
            session_agent_unloaded("s1", "late"),
        ]);
        let mut expected = vec![summary_instruction("", "")];
        if timeout.is_zero() {
            expected.push("agent_idle_all:main::".into());
        }
        expected.extend([summary_instruction("", ""), "agent_idle_all:main::".into()]);
        assert_eq!(script.finish(), expected);
    }
}

#[test]
fn creation_replayed_at_live_load_and_failure_without_unload() {
    let mut script = Script::new(serde_json::json!({"agent_idle_all": [hook(false)]}));
    script.live([
        session_started("s1"),
        session_agent_loaded("s1", "main"),
        extension_agent("failed", "test-extension"),
        Event::AgentStartFailed(tau_proto::AgentStartFailed {
            agent_id: tau_proto::AgentId::parse("failed").expect("failed agent id"),
            start_id: tau_proto::StartOperationId(7),
            phase: tau_proto::AgentStartPhase::SessionAgentLoaded,
            reason: tau_proto::AgentStartFailure::Internal,
        }),
        session_agent_loaded("s1", "summary"),
    ]);
    assert!(script.runtime.state().ignored_summary_agents.is_empty());
    script.replay([extension_agent("summary", "test-extension")]);
    script.live([
        agent_state("summary", Running),
        agent_state("main", Running),
        agent_state("main", Idle),
    ]);
    assert_eq!(script.finish(), ["agent_idle_all:main::"]);
}

#[test]
fn shutdown_and_unload_retire_only_owned_deadlines_and_ignore_late_results() {
    for shutdown in [true, false] {
        let mut script = Script::new(serde_json::json!({
            "agent_idle": [hook(true),{"delay_seconds":60,"osc1337":{"key":"later","value":"later:{{agent.name}}"}}],
            "agent_idle_all":[hook(false)]
        }));
        script.live([
            session_started("s1"),
            session_agent_loaded("s1", "main"),
            session_agent_loaded("s1", "worker"),
            agent_state("worker", Running),
            answer("worker", "p1", "old"),
        ]);
        script.tick(Duration::from_secs(60));
        let query_id = script
            .runtime
            .state()
            .idle
            .iter()
            .find_map(|pending| match &pending.state {
                IdleState::WaitingSummary { query_id, .. } => Some(query_id.clone()),
                _ => None,
            })
            .expect("pending summary");
        script.live([
            answer("main", "p2", "fresh"),
            agent_state("worker", Idle),
            if shutdown {
                session_shutdown("s1")
            } else {
                session_agent_unloaded("s1", "worker")
            },
            Event::StartAgentResult(tau_proto::StartAgentResult {
                query_id,
                text: "late".into(),
                error: None,
            }),
        ]);
        // Advance remaining static hooks without sleeping through the delay.
        script.tick(Duration::ZERO);
        script.tick(Duration::ZERO);
        for pending in &mut script.runtime.state_mut().idle {
            let IdleState::WaitingIdle { deadline } = &mut pending.state else {
                panic!("stale summary")
            };
            *deadline = Instant::now();
        }
        let mut expected = vec![summary_instruction("", "old")];
        if !shutdown {
            expected.extend([
                summary_instruction("", "fresh"),
                "agent_idle_all:worker::old".into(),
                "agent_idle:main::fresh".into(),
                "later:main".into(),
            ]);
        }
        assert_eq!(script.finish(), expected);
    }
}

#[test]
fn last_member_unload_clears_session_hook() {
    let mut script = Script::new(serde_json::json!({"agent_idle_all": [hook(false)]}));
    script.live([
        session_started("s1"),
        session_agent_loaded("s1", "worker"),
        agent_state("worker", Running),
        agent_state("worker", Idle),
        session_agent_unloaded("s1", "worker"),
    ]);
    assert!(script.finish().is_empty());
}

fn internal_submit() -> Event {
    let mut event = user_prompt_submitted("internal", PromptOriginator::User);
    let Event::AgentPromptSubmitted(prompt) = &mut event else {
        unreachable!()
    };
    prompt.message_class = tau_proto::PromptMessageClass::Internal;
    event
}

#[test]
fn new_work_drops_completed_context_even_without_a_visible_final() {
    for canceled in [false, true] {
        let mut script =
            Script::new(serde_json::json!({"agent_idle_all": [hook(false),hook(true)]}));
        script.live([
            session_started("s1"),
            session_agent_loaded("s1", "main"),
            agent_state("main", Running),
            user_prompt_submitted("old", PromptOriginator::User),
            answer("main", "p1", "previous"),
            agent_state("main", Idle),
            agent_state("main", Running),
        ]);
        if canceled {
            script.live([
                user_prompt_submitted("cancel", PromptOriginator::User),
                agent_prompt_started_for_agent("main", "p2"),
                agent_prompt_terminated("main", "p2"),
            ]);
        } else {
            script.live([
                internal_submit(),
                agent_prompt_started_for_agent("main", "p2"),
                answer("main", "p2", "internal answer"),
            ]);
        }
        script.live([agent_state("main", Idle)]);
        assert_eq!(
            script.finish(),
            [
                "agent_idle_all:main::".to_owned(),
                summary_instruction("", ""),
                "agent_idle_all:main::".into()
            ]
        );
    }
}

#[test]
fn canceled_text_and_rejected_finals_cannot_contaminate_next_answer() {
    for deferred in [false, true] {
        let mut script =
            Script::new(serde_json::json!({"agent_idle_all": [hook(false),hook(true)]}));
        script.live([
            session_started("s1"),
            session_agent_loaded("s1", "main"),
            agent_state("main", Running),
            user_prompt_submitted("obsolete", PromptOriginator::User),
            agent_prompt_started_for_agent("main", "p1"),
        ]);
        if deferred {
            script.live([
                Event::ToolRequest(tool_request_for_agent("main", "bg", PromptOriginator::User)),
                Event::ToolResult(tool_background_placeholder("bg", PromptOriginator::User)),
                answer("main", "p1", "deferred"),
            ]);
        }
        script.live([
            agent_prompt_terminated("main", "p1"),
            agent_state("main", Idle),
        ]);
        script.tick(Duration::ZERO);
        script.tick(Duration::ZERO);
        script.live([
            agent_state("main", Running),
            internal_submit(),
            agent_prompt_started_for_agent("main", "p2"),
            answer("main", "p1", "stale"),
            answer("main", "p2", "fresh"),
            agent_state("main", Idle),
        ]);
        assert_eq!(
            script.finish(),
            [
                "agent_idle_all:main::".to_owned(),
                summary_instruction("", ""),
                "agent_idle_all:main::".into(),
                "agent_idle_all:main::fresh".into(),
                summary_instruction("", "fresh"),
                "agent_idle_all:main::fresh".into()
            ]
        );
    }
}

#[test]
fn internal_final_does_not_replace_a_deferred_visible_answer() {
    let mut script = Script::new(serde_json::json!({
        "agent_idle_all": [hook(false),hook(true)],
        "agent_end": [{"osc1337":{"key":TEXT_VAR_NAME,"value":"{{turn.user_prompt}}:{{turn.agent_response}}"}}]
    }));
    script.live([
        session_started("s1"),
        session_agent_loaded("s1", "main"),
        agent_state("main", Running),
        user_prompt_submitted("visible", PromptOriginator::User),
        agent_prompt_started_for_agent("main", "p1"),
        Event::ToolRequest(tool_request_for_agent("main", "bg", PromptOriginator::User)),
        Event::ToolResult(tool_background_placeholder("bg", PromptOriginator::User)),
        answer("main", "p1", "original"),
        agent_state("main", Idle),
        agent_state("main", Running),
        internal_submit(),
        agent_prompt_started_for_agent("main", "p2"),
        answer("main", "p2", "internal"),
        agent_state("main", Idle),
    ]);
    script.tick(Duration::ZERO);
    script.tick(Duration::ZERO);
    script.live([Event::ToolBackgroundResult(tool_background_result(
        "bg",
        PromptOriginator::User,
    ))]);
    assert_eq!(
        script.finish(),
        [
            "agent_idle_all:main::".to_owned(),
            summary_instruction("", ""),
            "agent_idle_all:main::".into(),
            "visible:original".into()
        ]
    );
}
