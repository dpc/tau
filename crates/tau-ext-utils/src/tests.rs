use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::io::{Cursor, Read, Write};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use tau_proto::{
    AgentPromptSteered, Configure, HarnessInputMessage, HarnessInputReader, HarnessOutputMessage,
    HarnessOutputWriter, PromptMessageClass, UnixMicros,
};

use super::*;

mod cron;

/// Check the actual provider projection of a semantic tool result.
fn rendered(value: &CborValue) -> String {
    tau_proto::ToolResponse::from_cbor(value).render()
}

/// A rejected timer traverses ordinary SDK reporting and shared rendering
/// without repeating the reminder or malformed original fields.
#[test]
fn timer_failure_renders_identifier_and_payload() {
    let mut invoke = started(
        "invalid-timer",
        "agent",
        cbor_map(vec![
            ("action", CborValue::Text("schedule".into())),
            ("delay_seconds", CborValue::Bool(false)),
            (
                "message",
                CborValue::Text("private\n\u{1b}</tool_output>".into()),
            ),
        ]),
    );
    invoke.tool_name = tau_proto::ToolName::new("work_timer");
    let frames = run_default_frames([HarnessOutputMessage::deliver_live(
        UnixMicros::new(1),
        Event::ToolStarted(invoke),
    )]);
    let error = frames
        .iter()
        .find_map(|frame| match frame {
            HarnessInputMessage::Emit(emit) => match emit.event.as_ref() {
                Event::ToolErrorReported(error) => Some(error),
                _ => None,
            },
            _ => None,
        })
        .expect("timer error");
    let mut text = String::new();
    tau_proto::write_provider_tool_result_text(
        error.details.as_ref().expect("diagnostic"),
        tau_proto::ProviderToolResultStatus::Error {
            message: &error.message,
        },
        &mut text,
    )
    .expect("render");
    assert_eq!(text, "error: timer-failed\n\ndelay_seconds is required");
    assert_eq!(error.call_id.as_str(), "invalid-timer");
    let display = error.display.as_ref().expect("timer error display");
    assert_eq!(display.args, "schedule");
    assert_eq!(display.status, ToolUseStatus::Error);
    assert_eq!(display.status_text, "delay_seconds is required");
    assert!(display.payload.is_none());
}

/// The terminal UI never echoes unknown actions, even though model diagnostics
/// include the rejected value.
#[test]
fn timer_unknown_action_is_not_echoed_to_the_ui() {
    let mut invoke = started(
        "unknown-timer",
        "agent",
        cbor_map(vec![
            ("action", CborValue::Text("private\u{1b}action".into())),
            ("timer_id", CborValue::Text("private-id".into())),
        ]),
    );
    invoke.tool_name = tau_proto::ToolName::new("work_timer");
    let frames = run_default_frames([HarnessOutputMessage::deliver_live(
        UnixMicros::new(1),
        Event::ToolStarted(invoke),
    )]);
    let display = frames
        .iter()
        .find_map(|frame| match frame {
            HarnessInputMessage::Emit(emit) => match emit.event.as_ref() {
                Event::ToolErrorReported(error) => error.display.as_ref(),
                _ => None,
            },
            _ => None,
        })
        .expect("timer error display");
    assert!(display.args.is_empty());
    assert_eq!(display.status_text, "invalid timer action");
    assert!(display.payload.is_none());
}

/// History conflicts keep their recovery instruction in the shared payload.
#[test]
fn history_failure_keeps_recovery_out_of_headers() {
    let mut rt = runtime();
    rt.session_active = true;
    rt.papercut_history_supported = true;
    rt.papercut_history_storage = Some(Box::new(FakePapercutHistory {
        active: Rc::new(RefCell::new(None)),
        requests: Rc::new(RefCell::new(0)),
    }));
    let mut invoke = started(
        "history-conflict",
        "agent",
        cbor_map(vec![
            ("index", CborValue::Integer(12.into())),
            ("expected_generation", CborValue::Text("a".repeat(64))),
        ]),
    );
    invoke.tool_name = tau_proto::ToolName::new(PAPERCUT_READ_TOOL_NAME);
    let tau_client::ToolTerminalOutcome::Failure(error) =
        papercut_history_terminal(&rt, &invoke, PapercutHistoryAction::Read)
    else {
        panic!("a stale generation must report a history error");
    };
    let mut text = String::new();
    tau_proto::write_provider_tool_result_text(
        error.details.as_ref().expect("diagnostic"),
        tau_proto::ProviderToolResultStatus::Error {
            message: &error.message,
        },
        &mut text,
    )
    .expect("render");
    assert_eq!(
        text,
        "error: papercut-history-failed\n\npapercut records changed since listing; list again"
    );
    let display = error.display.expect("history error display");
    assert_eq!(display.args, "#12");
    assert_eq!(display.status, ToolUseStatus::Error);
    assert!(display.payload.is_none() && display.stats.is_empty());
}

/// Ensures JSONL decoding constructs only current-schema papercut records and
/// keeps an unsupported schema distinct from malformed typed attribution.
#[test]
fn papercut_record_parser_enforces_the_current_schema() {
    let record = PapercutRecord::parse_json_line(
        r#"{"schema":1,"agent_id":"agent-a","session_id":"session-a","timestamp_us":1,"report":"report"}"#,
    )
    .expect("current record");
    assert_eq!(record.agent_id().as_str(), "agent-a");
    assert_eq!(record.session_id().as_str(), "session-a");
    assert_eq!(record.timestamp_us(), UnixMicros::new(1));
    assert_eq!(record.report(), "report");
    assert_eq!(
        PapercutRecord::parse_json_line(
            r#"{"schema":2,"agent_id":"agent-a","session_id":"session-a","timestamp_us":1,"report":"report"}"#
        ),
        Err(PapercutRecordParseError::UnsupportedSchema)
    );
    assert_eq!(
        PapercutRecordParseError::UnsupportedSchema.to_string(),
        "papercut record uses an unsupported schema"
    );
    assert_eq!(
        PapercutRecord::parse_json_line(
            r#"{"schema":1,"agent_id":"agent/a","session_id":"session-a","timestamp_us":1,"report":"report"}"#
        ),
        Err(PapercutRecordParseError::Invalid)
    );
}

/// Thread-safe byte sink used by the manual extension writer thread.
#[derive(Clone, Default)]
pub(crate) struct SharedWriter(Arc<Mutex<Vec<u8>>>);

impl SharedWriter {
    /// Consume the only writer reference and return all protocol bytes.
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        Arc::try_unwrap(self.0)
            .expect("single writer reference")
            .into_inner()
            .expect("writer mutex")
    }
}

impl Write for SharedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .expect("writer mutex")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn run_frames(
    papercut_enabled: bool,
    deliveries: impl IntoIterator<Item = HarnessOutputMessage>,
) -> Vec<HarnessInputMessage> {
    configured_frames(
        papercut_enabled,
        tau_proto::ConfigurePurpose::Runtime,
        deliveries,
    )
}

/// Run the ordinary bootstrap with its empty built-in configuration.
fn run_default_frames(
    deliveries: impl IntoIterator<Item = HarnessOutputMessage>,
) -> Vec<HarnessInputMessage> {
    configured_default_frames(tau_proto::ConfigurePurpose::Runtime, deliveries)
}

/// Exercise the same production bootstrap for ordinary and inspection purposes.
fn configured_frames(
    papercut_enabled: bool,
    purpose: tau_proto::ConfigurePurpose,
    deliveries: impl IntoIterator<Item = HarnessOutputMessage>,
) -> Vec<HarnessInputMessage> {
    configured_frames_with_config(
        CborValue::Map(vec![(
            CborValue::Text("papercut".to_owned()),
            CborValue::Map(vec![(
                CborValue::Text("enable".to_owned()),
                CborValue::Bool(papercut_enabled),
            )]),
        )]),
        purpose,
        deliveries,
    )
}

/// Exercise production bootstrap with the empty built-in utility configuration.
fn configured_default_frames(
    purpose: tau_proto::ConfigurePurpose,
    deliveries: impl IntoIterator<Item = HarnessOutputMessage>,
) -> Vec<HarnessInputMessage> {
    configured_frames_with_config(CborValue::Map(Vec::new()), purpose, deliveries)
}

/// Exercise production bootstrap with one fully specified extension
/// configuration.
fn configured_frames_with_config(
    config: CborValue,
    purpose: tau_proto::ConfigurePurpose,
    deliveries: impl IntoIterator<Item = HarnessOutputMessage>,
) -> Vec<HarnessInputMessage> {
    let input = configured_input(config, purpose, deliveries);
    let output = SharedWriter::default();
    run(Cursor::new(input), output.clone()).expect("run std-utils");
    read_frames(output)
}

fn configured_input(
    config: CborValue,
    purpose: tau_proto::ConfigurePurpose,
    deliveries: impl IntoIterator<Item = HarnessOutputMessage>,
) -> Vec<u8> {
    let configure = HarnessOutputMessage::Configure(Configure {
        blob_limits: Default::default(),
        purpose,
        harness_protocol_version: Some(tau_proto::PROTOCOL_VERSION),
        tool_prefix: Some(tau_proto::ToolNamePrefix::parse("work").expect("prefix")),
        instance_name: tau_proto::ExtensionName::parse("std-utils").expect("extension name"),
        config,
        state_dir: None,
        secrets: BTreeMap::new(),
        absent_optional_secrets: Default::default(),
        settings_files: Default::default(),
    });
    let mut input = Vec::new();
    let mut input_writer = HarnessOutputWriter::new(&mut input);
    input_writer
        .write_message(&configure)
        .expect("configure input");
    for delivery in deliveries {
        input_writer
            .write_message(&delivery)
            .expect("delivery input");
    }
    input_writer.flush().expect("flush configure input");
    input
}

fn read_frames(output: SharedWriter) -> Vec<HarnessInputMessage> {
    let mut reader = HarnessInputReader::new(Cursor::new(output.into_bytes()));
    let mut frames = Vec::new();
    while let Some(frame) = reader.read_message().expect("read output frame") {
        frames.push(frame);
    }
    frames
}

/// Inspection shares complete configured registrations, including prefix, group
/// and prompt metadata, but emits no ordinary startup or storage messages.
#[test]
fn inspection_matches_configured_utility_declarations() {
    for enabled in [false, true] {
        let ordinary = startup_frames(enabled);
        let HarnessInputMessage::Hello(hello) = &ordinary[0] else {
            panic!("ordinary startup begins with Hello");
        };
        assert_eq!(
            hello.build_identity,
            Some(tau_client::package_build_identity!())
        );
        let expected: Vec<_> = ordinary
            .into_iter()
            .filter_map(|frame| match frame {
                HarnessInputMessage::Emit(emit) => match *emit.event {
                    Event::ToolRegistrationDeclared(tool) => Some(tool),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        let inspected = configured_frames(
            enabled,
            tau_proto::ConfigurePurpose::DeclarationInspection,
            [],
        );
        let [
            HarnessInputMessage::Hello(hello),
            HarnessInputMessage::InspectionComplete(result),
        ] = inspected.as_slice()
        else {
            panic!("inspection must emit only Hello and completion");
        };
        assert!(hello.declaration_inspection);
        assert_eq!(
            hello.build_identity,
            Some(tau_client::package_build_identity!())
        );
        assert_eq!(result.tools, expected);
        assert!(result.gaps.is_empty());
        assert!(result.providers.is_empty());
        assert!(result.prompt_fragments.is_empty());
    }
}

fn startup_frames(papercut_enabled: bool) -> Vec<HarnessInputMessage> {
    run_frames(papercut_enabled, [])
}

fn declared_tool_names(frames: &[HarnessInputMessage]) -> Vec<String> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            HarnessInputMessage::Emit(emit) => match emit.event.as_ref() {
                Event::ToolRegistrationDeclared(registration) => {
                    Some(registration.tool.name.to_string())
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn cbor_map(entries: Vec<(&str, CborValue)>) -> CborValue {
    CborValue::Map(
        entries
            .into_iter()
            .map(|(key, value)| (CborValue::Text(key.to_owned()), value))
            .collect(),
    )
}

fn started(call_id: &str, agent: &str, args: CborValue) -> ToolStarted {
    ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: tau_proto::ToolInvocationPolicy::default(),
        call_id: tau_proto::ToolCallId::new(call_id),
        tool_name: tau_proto::ToolName::new(TIMER_TOOL_NAME),
        arguments: args,
        agent_id: AgentId::parse(agent).expect("agent id"),
        originator: tau_proto::PromptOriginator::User,
    }
}

/// Deterministic UTC host-timezone source for timer runtime tests.
struct FixedHostTimezoneProvider;

impl HostTimezoneProvider for FixedHostTimezoneProvider {
    fn current_timezone(&self) -> Result<TimeZone, String> {
        Ok(TimeZone::UTC)
    }
}

/// Scripted host-timezone source for refresh and failure-recovery tests.
struct ScriptedHostTimezoneProvider {
    /// Ordered results returned by refresh attempts.
    results: Rc<RefCell<VecDeque<Result<TimeZone, String>>>>,
}

fn central_europe_timezone() -> TimeZone {
    TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").expect("Central European timezone")
}

fn eastern_timezone() -> TimeZone {
    TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").expect("Eastern timezone")
}

fn japan_timezone() -> TimeZone {
    TimeZone::posix("JST-9").expect("Japan timezone")
}

impl HostTimezoneProvider for ScriptedHostTimezoneProvider {
    fn current_timezone(&self) -> Result<TimeZone, String> {
        self.results
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Err("scripted timezone results exhausted".to_owned()))
    }
}

fn runtime() -> TimerRuntime {
    runtime_with_timezone_provider(Box::new(FixedHostTimezoneProvider))
}

fn runtime_with_timezone_provider(
    timezone_provider: Box<dyn HostTimezoneProvider>,
) -> TimerRuntime {
    TimerRuntime {
        owns_presets: true,
        awaiting_presets: None,
        held_timer_calls: Vec::new(),
        handle: None,
        timers: HashMap::new(),
        timezone_provider,
        local_timezone: None,
        timezone_checked_at: None,
        pending_invocations: HashMap::new(),
        replay_complete_agents: HashSet::new(),
        reported_timer_agents: HashSet::new(),
        timer_tool_name: None,
        papercut_tool_name: None,
        papercut_history_tool_names: Vec::new(),
        read_image_tool_name: None,
        read_audio_tool_name: None,
        bound_session_id: None,
        session_active: false,
        papercut_storage: None,
        papercut_history_storage: None,
        papercut_history_supported: false,
        blob_images: None,
    }
}

/// Delayed live deliveries must reconstruct the same initial deadlines on
/// cold replay. Listing an overdue timer still uses handling time.
#[test]
fn delayed_live_timer_delivery_matches_cold_replay() {
    let input = configured_input(CborValue::Map(Vec::new()), Default::default(), []);
    let output = SharedWriter::default();
    let start_runtime = |output| {
        TauExtensionRunner::new(UtilsExtension)
            .start_manual_loop(Cursor::new(input.clone()), output, runtime())
            .expect("start timer delivery runtime")
    };
    let mut live = start_runtime(output.clone());
    let recorded_at = UnixMicros::new(1_767_254_399_000_000); // 2026-01-01 07:59:59Z
    let calls = [
        (
            "daily",
            vec![
                ("daily_time", text_result("08:00".into())),
                ("utc", CborValue::Bool(true)),
            ],
            add_seconds(recorded_at, 1),
        ),
        (
            "relative",
            vec![("delay_seconds", CborValue::Integer(10.into()))],
            add_seconds(recorded_at, 10),
        ),
    ]
    .map(|(id, mut timing, expected)| {
        timing.extend([
            ("action", text_result("schedule".into())),
            ("message", text_result("wake".into())),
        ]);
        (started(id, "agent-one", cbor_map(timing)), expected)
    });
    let deadline = |state: &TimerRuntime, invoke: &ToolStarted| {
        state
            .timers
            .get(&TimerKey {
                agent_id: invoke.agent_id.clone(),
                timer_id: invoke.call_id.to_string(),
            })
            .and_then(TimerEntry::next_fire_at)
    };
    for (invoke, expected) in &calls {
        handle_delivery(
            &mut live,
            HarnessOutputMessage::deliver_live(recorded_at, Event::ToolStarted(invoke.clone())),
        )
        .expect("deliver live timer call");
        assert_eq!(deadline(live.state(), invoke), Some(*expected));
    }
    let list = started(
        "list",
        "agent-one",
        cbor_map(vec![("action", text_result("list".into()))]),
    );
    handle_delivery(
        &mut live,
        HarnessOutputMessage::deliver_live(recorded_at, Event::ToolStarted(list)),
    )
    .expect("deliver live list call");
    live.finish().expect("flush live tool receipts");

    let results: Vec<_> = read_frames(output)
        .into_iter()
        .filter_map(|frame| match frame {
            HarnessInputMessage::Emit(emit) => match *emit.event {
                Event::ToolResultReported(result) => Some(result),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 3);
    assert!(rendered(&results[2].result).contains("daily: due in 0s, daily at 08:00 UTC"));
    assert!(rendered(&results[2].result).contains("relative: due in 0s, one-shot"));

    let mut replay = start_runtime(SharedWriter::default());
    for ((invoke, expected), result) in calls.into_iter().zip(results) {
        assert_eq!(result.call_id, invoke.call_id);
        handle_delivery(
            &mut replay,
            HarnessOutputMessage::deliver_replay(recorded_at, Event::ToolStarted(invoke.clone())),
        )
        .expect("replay timer start");
        handle_delivery(
            &mut replay,
            HarnessOutputMessage::deliver_replay(
                add_seconds(recorded_at, 60),
                Event::ToolResult(result),
            ),
        )
        .expect("replay timer result");
        assert_eq!(deadline(replay.state(), &invoke), Some(expected));
    }
    replay.finish().expect("finish replay runtime");
}

/// Invoke the normal live schedule mutation path in focused state tests.
fn schedule_timer(
    runtime: &mut TimerRuntime,
    agent_id: &AgentId,
    args: ScheduleArgs,
    now: UnixMicros,
) -> Result<CborValue, String> {
    runtime.schedule_timer(agent_id, args, now, ScheduleMutationSource::Live)
}

/// Deterministic in-memory append target for papercut unit tests.
#[derive(Clone, Default)]
struct FakePapercutStorage {
    /// Complete lines accepted by the fake harness.
    lines: Rc<RefCell<Vec<Vec<u8>>>>,
    /// Whether the next append should model a harness storage rejection.
    fail: bool,
}

impl PapercutStorage for FakePapercutStorage {
    fn append_papercut(&self, contents: Vec<u8>) -> Result<(), String> {
        if self.fail {
            return Err("permission: memory-only storage unavailable".to_owned());
        }
        self.lines.borrow_mut().push(contents);
        Ok(())
    }
}

/// Due timer wakeups must explicitly request `persist=false` publication so
/// first-party behavior does not depend only on the event default.
#[test]
fn timer_wakeup_message_uses_persist_false() {
    let message = FireRecord {
        agent_id: AgentId::parse("agent-one").expect("agent id"),
        timer_id: "wake".to_owned(),
        prompt: "wake now".to_owned(),
        ctx_id: "timer:wake:1".to_owned(),
    }
    .into_internal_prompt_message();
    assert!(matches!(
        message,
        HarnessInputMessage::Emit(emit)
            if !emit.persist
                && matches!(
                    emit.event.as_ref(),
                    Event::ExtInternalPromptSubmitRequest(request)
                         if request.content.body() == "wake now"
                             && request.delivery_delay == Some(Duration::ZERO)
                             && request.ctx_id.as_deref() == Some("timer:wake:1")
                             && request.activation_kind
                                 == Some(tau_proto::InternalPromptActivationKind::Timer)
                 )
    ));
}

/// Large maxLength grammar repetitions break llama.cpp tool loading; keep the
/// byte limit in runtime validation rather than the generated grammar.
#[test]
fn timer_message_schema_avoids_large_grammar_repetitions() {
    let parameters = timer_tool_spec().parameters.expect("parameters");
    assert!(
        parameters["properties"]["message"]
            .get("maxLength")
            .is_none()
    );
}

/// Restore folding waits for the agent replay boundary before firing an
/// overdue timer.
#[test]
fn overdue_timer_waits_for_agent_replay_complete() {
    let mut rt = runtime();
    let agent = AgentId::parse("agent-one").expect("agent id");
    let base = UnixMicros::new(1_000_000);
    let args = cbor_map(vec![
        ("action", CborValue::Text("schedule".to_owned())),
        ("timer_id", CborValue::Text("wake".to_owned())),
        ("delay_seconds", CborValue::Integer(10.into())),
        ("message", CborValue::Text("hello".to_owned())),
    ]);
    let start = started("call-1", agent.as_ref(), args);
    rt.handle_started_replay(&start, Some(base));
    rt.handle_result_replay(&ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: start.call_id.clone(),
        tool_name: start.tool_name.clone(),
        tool_type: ToolType::Function,
        result: CborValue::Text("ok".to_owned()),
        provider_content: Vec::new(),
        kind: ToolResultKind::Final,
        display: None,
        originator: tau_proto::PromptOriginator::User,
    });

    assert!(rt.collect_due(add_seconds(base, 15)).is_empty());
    rt.complete_agent_replay(&AgentReplayComplete {
        timer_presets_pending: false,
        agent_id: agent.clone(),
        session_id: None,
        error: None,
    })
    .expect("complete");
    let fires = rt.collect_due(add_seconds(base, 15));
    assert_eq!(fires.len(), 1);
    assert_eq!(fires[0].ctx_id, "timer:wake:1");
}

/// Replay an actual configured reminder across several missed weeks. Repeated
/// current-session announcements must not reinstall a reminder cancelled by
/// the ordinary tool after that installation.
#[test]
fn replayed_weekly_preset_fires_once_or_respects_later_cancel() {
    let session = tau_proto::SessionId::parse("session-a").expect("valid session");
    let agent = AgentId::parse("agent-one").expect("valid agent");
    let snapshot = || {
        HarnessOutputMessage::deliver(Event::SessionStarted(tau_proto::SessionStarted {
            session_id: session.clone(),
            reason: tau_proto::SessionStartReason::Resume,
        }))
    };
    let clock = UnixMicros::new(1_767_254_400_000_000);
    let mut timer: tau_proto::timer_preset::TimerPreset =
        serde_json::from_value(serde_json::json!({
            "daily_time":"08:00", "weekday":"thursday", "utc":true, "message":"weekly agenda"
        }))
        .expect("valid weekly preset");
    for cancel in [false, true] {
        // Stop exactly four Thursdays earlier; the end is exclusive.
        timer.fire_if_missed = Some(true);
        let applied = tau_proto::timer_preset::AgentTimerPresetsApplied {
            session_id: session.clone(),
            agent_id: agent.clone(),
            started_at: clock,
            previous_end: Some(UnixMicros::new(clock.get() - 28 * 86_400_000_000)),
            timers: BTreeMap::from([("agenda".to_owned(), timer.clone())]),
        };
        let mut frames = vec![
            snapshot(),
            HarnessOutputMessage::deliver_replay(clock, Event::AgentTimerPresetsApplied(applied)),
        ];
        if cancel {
            let mut call = started(
                "cancel-agenda",
                agent.as_ref(),
                cbor_map(vec![
                    ("action", text_result("cancel".into())),
                    ("timer_id", text_result("agenda".into())),
                ]),
            );
            call.tool_name = tau_proto::ToolName::new("work_timer");
            frames.push(HarnessOutputMessage::deliver_replay(
                clock,
                Event::ToolStarted(call.clone()),
            ));
            frames.push(HarnessOutputMessage::deliver_replay(
                clock,
                Event::ProviderToolResult(ToolResult {
                    captured_output: None,
                    presentation: Default::default(),
                    call_id: call.call_id,
                    tool_name: call.tool_name,
                    tool_type: ToolType::Function,
                    result: CborValue::Null,
                    provider_content: vec![],
                    kind: ToolResultKind::Final,
                    display: None,
                    originator: tau_proto::PromptOriginator::User,
                }),
            ));
        }
        frames.push(snapshot());
        frames.push(HarnessOutputMessage::deliver(Event::AgentReplayComplete(
            AgentReplayComplete {
                timer_presets_pending: false,
                agent_id: agent.clone(),
                session_id: Some(session.clone()),
                error: None,
            },
        )));
        let wakes = run_default_frames(frames).into_iter().filter(|frame| matches!(frame,
            HarnessInputMessage::Emit(emit) if matches!(emit.event.as_ref(), Event::ExtInternalPromptSubmitRequest(request)
                if request.content.body().contains("weekly agenda")))).count();
        assert_eq!(wakes, usize::from(!cancel));
    }
}

/// A parked resume installation must not let the superseded reminder past
/// the restore gate. An ordinary list call during the handoff cannot open it.
#[test]
fn pending_preset_at_replay_boundary_waits_for_live_replacement() {
    let agent = AgentId::parse("agent-one").expect("valid agent");
    let session = tau_proto::SessionId::parse("session-a").expect("valid session");
    let old_clock = UnixMicros::new(1);
    let preset = |message, clock| {
        Event::AgentTimerPresetsApplied(tau_proto::timer_preset::AgentTimerPresetsApplied {
            session_id: session.clone(),
            agent_id: agent.clone(),
            started_at: clock,
            previous_end: None,
            timers: BTreeMap::from([(
                "agenda".into(),
                serde_json::from_value(serde_json::json!({
                    "delay_seconds":10,"message":message
                }))
                .expect("valid relative preset"),
            )]),
        })
    };
    let boundary = |pending| {
        HarnessOutputMessage::deliver(Event::AgentReplayComplete(AgentReplayComplete {
            agent_id: agent.clone(),
            session_id: Some(session.clone()),
            error: None,
            timer_presets_pending: pending,
        }))
    };
    let mut list = started(
        "list",
        agent.as_ref(),
        cbor_map(vec![("action", text_result("list".into()))]),
    );
    list.tool_name = tau_proto::ToolName::new("work_timer");
    let start = || {
        HarnessOutputMessage::deliver(Event::SessionStarted(tau_proto::SessionStarted {
            session_id: session.clone(),
            reason: tau_proto::SessionStartReason::Resume,
        }))
    };
    let abandoned = run_default_frames([
        start(),
        HarnessOutputMessage::deliver_replay(old_clock, preset("retained", old_clock)),
        boundary(true),
        HarnessOutputMessage::deliver(Event::AgentTimerPresetsAbandoned(
            tau_proto::timer_preset::AgentTimerPresetsAbandoned {
                agent_id: agent.clone(),
                session_id: session.clone(),
            },
        )),
    ]);
    assert_eq!(
        abandoned
            .iter()
            .filter_map(|frame| match frame {
                HarnessInputMessage::Emit(emit) => match emit.event.as_ref() {
                    Event::ExtInternalPromptSubmitRequest(request) => Some(request.content.body()),
                    _ => None,
                },
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["Timer `agenda` fired: retained"]
    );
    let mut cancel = list.clone();
    cancel.arguments = cbor_map(vec![
        ("action", text_result("cancel".into())),
        ("timer_id", text_result("agenda".into())),
    ]);
    let cancelled = run_default_frames([
        start(),
        HarnessOutputMessage::deliver_replay(old_clock, preset("superseded", old_clock)),
        boundary(true),
        HarnessOutputMessage::deliver_live(old_clock, Event::ToolStarted(cancel)),
        HarnessOutputMessage::deliver_live(old_clock, preset("replacement", old_clock)),
        boundary(false),
    ]);
    assert!(cancelled.iter().any(|frame| matches!(frame, HarnessInputMessage::Emit(emit) if matches!(emit.event.as_ref(), Event::ToolResultReported(_)) )));
    assert!(!cancelled.iter().any(|frame| matches!(frame, HarnessInputMessage::Emit(emit) if matches!(emit.event.as_ref(), Event::ExtInternalPromptSubmitRequest(_)) )));
    let frames = run_default_frames([
        start(),
        HarnessOutputMessage::deliver_replay(old_clock, preset("superseded", old_clock)),
        boundary(true),
        HarnessOutputMessage::deliver_live(old_clock, Event::ToolStarted(list)),
        HarnessOutputMessage::deliver_live(old_clock, preset("replacement", old_clock)),
        boundary(false),
    ]);
    let listing = frames
        .iter()
        .find_map(|frame| match frame {
            HarnessInputMessage::Emit(emit) => match emit.event.as_ref() {
                Event::ToolResultReported(result) if result.call_id.as_str() == "list" => {
                    Some(rendered(&result.result))
                }
                _ => None,
            },
            _ => None,
        })
        .expect("held list result");
    assert!(listing.contains("agenda: due in 0s, one-shot"));
    let wakes = frames
        .iter()
        .filter_map(|frame| match frame {
            HarnessInputMessage::Emit(emit) => match emit.event.as_ref() {
                Event::ExtInternalPromptSubmitRequest(request) => Some(request.content.body()),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(wakes, ["Timer `agenda` fired: replacement"]);
}

/// Replay terminal correlation keeps the typed call id from the start through
/// result and error handling, leaving unknown terminals inert and preserving
/// the established fallback timer id.
#[test]
fn replay_terminal_correlation_preserves_typed_call_ids_and_fallback_timer_ids() {
    let mut rt = runtime();
    let agent = AgentId::parse("agent-one").expect("agent id");
    let first = started(
        "call/one?",
        agent.as_ref(),
        cbor_map(vec![
            ("action", CborValue::Text("schedule".to_owned())),
            ("delay_seconds", CborValue::Integer(10.into())),
            ("message", CborValue::Text("wake".to_owned())),
        ]),
    );
    let second = started(
        "call-error",
        agent.as_ref(),
        cbor_map(vec![
            ("action", CborValue::Text("schedule".to_owned())),
            ("timer_id", CborValue::Text("discarded".to_owned())),
            ("delay_seconds", CborValue::Integer(10.into())),
            ("message", CborValue::Text("wake".to_owned())),
        ]),
    );

    rt.handle_started_replay(&first, Some(UnixMicros::new(0)));
    rt.handle_started_replay(&second, Some(UnixMicros::new(0)));
    assert_eq!(
        rt.pending_invocations
            .get(&first.call_id)
            .expect("first pending invocation")
            .call_id,
        first.call_id
    );

    let unknown = ToolCallId::new("unknown");
    rt.handle_error_replay(&unknown);
    assert_eq!(rt.pending_invocations.len(), 2);

    rt.handle_error_replay(&second.call_id);
    rt.handle_result_replay(&ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: second.call_id.clone(),
        tool_name: second.tool_name.clone(),
        tool_type: ToolType::Function,
        result: CborValue::Text("ok".to_owned()),
        provider_content: Vec::new(),
        kind: ToolResultKind::Final,
        display: None,
        originator: tau_proto::PromptOriginator::User,
    });
    assert!(!rt.timers.contains_key(&TimerKey {
        agent_id: agent.clone(),
        timer_id: "discarded".to_owned(),
    }));

    rt.handle_result_replay(&ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: first.call_id.clone(),
        tool_name: first.tool_name.clone(),
        tool_type: ToolType::Function,
        result: runtime()
            .handle_live_tool(&first, UnixMicros::new(0))
            .expect("live generated-id schedule")
            .result,
        provider_content: Vec::new(),
        kind: ToolResultKind::Final,
        display: None,
        originator: tau_proto::PromptOriginator::User,
    });
    assert!(rt.pending_invocations.is_empty());
    assert!(rt.timers.contains_key(&TimerKey {
        agent_id: agent,
        timer_id: "call-one-".to_owned(),
    }));
}

/// Periodic timers coalesce missed downtime into one prompt and advance
/// past now.
#[test]
fn periodic_timer_coalesces_missed_intervals() {
    let mut rt = runtime();
    let agent = AgentId::parse("agent-one").expect("agent id");
    rt.replay_complete_agents.insert(agent.clone());
    schedule_timer(
        &mut rt,
        &agent,
        ScheduleArgs {
            timer_id: "tick".to_owned(),
            timing: ScheduleTiming::Relative {
                delay_seconds: 1,
                interval_seconds: Some(10),
            },
            message: "tick".to_owned(),
        },
        UnixMicros::new(0),
    )
    .expect("schedule");
    let fires = rt.collect_due(UnixMicros::new(35_000_000));
    assert_eq!(fires.len(), 1);
    assert!(fires[0].prompt.contains("Coalesced 4 missed"));
    let timer = rt
        .timers
        .get(&TimerKey {
            agent_id: agent,
            timer_id: "tick".to_owned(),
        })
        .expect("timer");
    assert!(UnixMicros::new(35_000_000) < timer.next_fire_at().expect("resolved deadline"));
}

/// Daily UTC timers coalesce every overdue wall-clock occurrence into one
/// wakeup and preserve the next requested time of day.
#[test]
fn daily_timer_coalesces_overdue_occurrences() {
    let mut rt = runtime();
    let agent = AgentId::parse("agent-one").expect("agent id");
    rt.replay_complete_agents.insert(agent.clone());
    let scheduled_at = UnixMicros::new(1_767_254_400_000_000); // 2026-01-01 08:00Z
    schedule_timer(
        &mut rt,
        &agent,
        ScheduleArgs {
            timer_id: "agenda".to_owned(),
            timing: ScheduleTiming::WallClock(WallClockSchedule::Daily(
                DailySchedule::parse("08:00", WallClockZone::Utc).expect("daily schedule"),
            )),
            message: "prepare agenda".to_owned(),
        },
        scheduled_at,
    )
    .expect("schedule");

    let fires = rt.collect_due(UnixMicros::new(1_767_517_200_000_000)); // Jan 4 09:00Z

    assert_eq!(fires.len(), 1);
    assert!(fires[0].prompt.contains("Coalesced 3 missed"));
    let timer = rt
        .timers
        .get(&TimerKey {
            agent_id: agent,
            timer_id: "agenda".to_owned(),
        })
        .expect("daily timer retained");
    assert_eq!(
        timer.next_fire_at(),
        Some(UnixMicros::new(1_767_600_000_000_000)) // Jan 5 08:00Z
    );
}

/// Daily schedule parsing requires one timing mode and keeps UTC scoped to
/// wall-clock schedules without changing relative arguments.
#[test]
fn daily_schedule_arguments_are_closed_and_mutually_exclusive() {
    let daily = cbor_map(vec![
        ("action", CborValue::Text("schedule".to_owned())),
        ("timer_id", CborValue::Text("agenda".to_owned())),
        ("daily_time", CborValue::Text("08:00".to_owned())),
        ("utc", CborValue::Bool(true)),
        ("message", CborValue::Text("prepare agenda".to_owned())),
    ]);
    let parsed = parse_action(&daily, "call-daily").expect("daily action");
    assert!(matches!(
        parsed,
        TimerAction::Schedule(ScheduleArgs {
            timing: ScheduleTiming::WallClock(WallClockSchedule::Daily(_)),
            ..
        })
    ));

    let both = cbor_map(vec![
        ("action", CborValue::Text("schedule".to_owned())),
        ("daily_time", CborValue::Text("08:00".to_owned())),
        ("delay_seconds", CborValue::Integer(60.into())),
        ("message", CborValue::Text("invalid".to_owned())),
    ]);
    assert!(parse_action(&both, "call-both").is_err());

    let relative_utc = cbor_map(vec![
        ("action", CborValue::Text("schedule".to_owned())),
        ("delay_seconds", CborValue::Integer(60.into())),
        ("utc", CborValue::Bool(false)),
        ("message", CborValue::Text("invalid".to_owned())),
    ]);
    assert!(parse_action(&relative_utc, "call-relative").is_err());
}

/// The weekly tool shape uses the same validated calendar schedule for
/// execution, display, and replay.
#[test]
fn weekly_timer_tool_displays_validated_weekday_and_rejects_invalid_modes() {
    let args = |day, time| {
        let mut fields = vec![
            ("action", CborValue::Text("schedule".to_owned())),
            ("weekday", CborValue::Text(day)),
            ("message", CborValue::Text("review".to_owned())),
        ];
        if time {
            fields.push(("daily_time", CborValue::Text("16:30".to_owned())));
        } else {
            fields.push(("delay_seconds", CborValue::Integer(60.into())));
        }
        cbor_map(fields)
    };
    let weekly = args("friday".to_owned(), true);
    assert!(timer_display_args(&weekly, "weekly").contains("every Friday at 16:30 local"));
    assert!(parse_action(&args("holiday".to_owned(), true), "bad").is_err());
    assert!(parse_action(&args("friday".to_owned(), false), "bad").is_err());
}

/// An interval-only schedule has no defined first firing, so it must retain the
/// explicit initial-delay rejection rather than silently acquiring a default.
#[test]
fn interval_schedule_requires_an_initial_delay() {
    let interval_only = cbor_map(vec![
        ("action", CborValue::Text("schedule".to_owned())),
        ("interval_seconds", CborValue::Integer(60.into())),
        ("message", CborValue::Text("wake".to_owned())),
    ]);

    assert_eq!(
        parse_action(&interval_only, "call-interval"),
        Err("delay_seconds is required with interval_seconds to set the initial delay".to_owned())
    );
}

/// One cadence-bounded timezone snapshot preserves an already-due occurrence
/// across a zone change and a backward clock move cannot repeat it.
#[test]
fn local_timezone_refresh_preserves_due_and_backward_clock_progress() {
    let results = Rc::new(RefCell::new(VecDeque::from([
        Ok(central_europe_timezone()),
        Ok(eastern_timezone()),
        Ok(japan_timezone()),
    ])));
    let mut rt = runtime_with_timezone_provider(Box::new(ScriptedHostTimezoneProvider {
        results: Rc::clone(&results),
    }));
    let agent = AgentId::parse("agent-one").expect("agent id");
    rt.replay_complete_agents.insert(agent.clone());
    let scheduled_at = UnixMicros::new(1_767_225_600_000_000); // 2026-01-01 00:00Z
    schedule_timer(
        &mut rt,
        &agent,
        ScheduleArgs {
            timer_id: "local".to_owned(),
            timing: ScheduleTiming::WallClock(WallClockSchedule::Daily(
                DailySchedule::parse("08:00", WallClockZone::Local).expect("daily schedule"),
            )),
            message: "wake".to_owned(),
        },
        scheduled_at,
    )
    .expect("schedule");

    let due = UnixMicros::new(1_767_250_860_000_000); // 2026-01-01 07:01Z
    rt.timezone_checked_at = Instant::now().checked_sub(Duration::from_secs(60));
    assert_eq!(rt.collect_due(due).len(), 1);
    let backward = UnixMicros::new(1_767_247_200_000_000); // 2026-01-01 06:00Z
    rt.timezone_checked_at = Instant::now().checked_sub(Duration::from_secs(60));
    assert!(rt.collect_due(backward).is_empty());
    let timer = rt
        .timers
        .get(&TimerKey {
            agent_id: agent,
            timer_id: "local".to_owned(),
        })
        .expect("daily timer");
    assert!(due < timer.next_fire_at().expect("resolved deadline"));
    assert!(results.borrow().is_empty());
}

/// Host timezone lookup occurs once at scheduling and not again before the
/// 60-second refresh boundary, then applies the next shared snapshot.
#[test]
fn local_timezone_refresh_obeys_sixty_second_cadence() {
    let results = Rc::new(RefCell::new(VecDeque::from([
        Ok(central_europe_timezone()),
        Ok(eastern_timezone()),
    ])));
    let mut rt = runtime_with_timezone_provider(Box::new(ScriptedHostTimezoneProvider {
        results: Rc::clone(&results),
    }));
    let agent = AgentId::parse("agent-one").expect("agent id");
    rt.replay_complete_agents.insert(agent.clone());
    let start = UnixMicros::new(1_767_225_600_000_000);
    schedule_timer(
        &mut rt,
        &agent,
        ScheduleArgs {
            timer_id: "cadence".to_owned(),
            timing: ScheduleTiming::WallClock(WallClockSchedule::Daily(
                DailySchedule::parse("08:00", WallClockZone::Local).expect("daily schedule"),
            )),
            message: "wake".to_owned(),
        },
        start,
    )
    .expect("schedule");

    assert!(rt.collect_due(add_seconds(start, 59)).is_empty());
    assert_eq!(results.borrow().len(), 1);
    rt.timezone_checked_at = Instant::now().checked_sub(Duration::from_secs(60));
    assert!(rt.collect_due(add_seconds(start, 60)).is_empty());
    assert!(results.borrow().is_empty());
    assert_eq!(
        rt.timers
            .get(&TimerKey {
                agent_id: agent,
                timer_id: "cadence".to_owned(),
            })
            .expect("timer")
            .next_fire_at(),
        Some(UnixMicros::new(1_767_272_400_000_000)) // Jan 1 13:00Z
    );
}

/// An accepted local schedule remains reconstructable when timezone lookup is
/// transiently unavailable and becomes due after a later shared refresh.
#[test]
fn restored_local_timer_recovers_after_timezone_lookup_failure() {
    let results = Rc::new(RefCell::new(VecDeque::from([
        Err("timezone unavailable".to_owned()),
        Ok(central_europe_timezone()),
    ])));
    let mut rt = runtime_with_timezone_provider(Box::new(ScriptedHostTimezoneProvider {
        results: Rc::clone(&results),
    }));
    let agent = AgentId::parse("agent-one").expect("agent id");
    let started_at = UnixMicros::new(1_767_225_600_000_000); // 2026-01-01 00:00Z
    let start = started(
        "call-local",
        agent.as_ref(),
        cbor_map(vec![
            ("action", CborValue::Text("schedule".to_owned())),
            ("timer_id", CborValue::Text("local".to_owned())),
            ("daily_time", CborValue::Text("08:00".to_owned())),
            ("message", CborValue::Text("wake".to_owned())),
        ]),
    );
    rt.handle_started_replay(&start, Some(started_at));
    rt.handle_result_replay(&ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: start.call_id.clone(),
        tool_name: start.tool_name.clone(),
        tool_type: ToolType::Function,
        result: CborValue::Text("ok".to_owned()),
        provider_content: Vec::new(),
        kind: ToolResultKind::Final,
        display: None,
        originator: tau_proto::PromptOriginator::User,
    });
    assert_eq!(
        rendered(&rt.list_timers(&agent, started_at).result),
        "count: 1\nformat: timer_id: deadline, recurrence\n\nlocal: awaiting local timezone, daily at 08:00 local"
    );
    rt.replay_complete_agents.insert(agent.clone());
    rt.timezone_checked_at = None;

    let fires = rt.collect_due(UnixMicros::new(1_767_344_400_000_000)); // Jan 2 09:00Z

    assert_eq!(fires.len(), 1);
    assert!(fires[0].prompt.contains("Coalesced 2 missed"));
    assert!(results.borrow().is_empty());
}

/// Replay uses the recorded tool-start timestamp, so a result committed just
/// after the requested minute cannot move the first firing to tomorrow.
#[test]
fn replay_schedule_anchor_matches_live_across_exact_minute_boundary() {
    let mut rt = runtime();
    let agent = AgentId::parse("agent-one").expect("agent id");
    let started_at = UnixMicros::new(1_767_254_399_999_000); // 07:59:59.999Z
    let start = started(
        "call-boundary",
        agent.as_ref(),
        cbor_map(vec![
            ("action", CborValue::Text("schedule".to_owned())),
            ("timer_id", CborValue::Text("boundary".to_owned())),
            ("daily_time", CborValue::Text("08:00".to_owned())),
            ("utc", CborValue::Bool(true)),
            ("message", CborValue::Text("wake".to_owned())),
        ]),
    );
    rt.handle_started_replay(&start, Some(started_at));
    rt.handle_result_replay(&ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: start.call_id,
        tool_name: start.tool_name,
        tool_type: ToolType::Function,
        result: CborValue::Text("ok".to_owned()),
        provider_content: Vec::new(),
        kind: ToolResultKind::Final,
        display: None,
        originator: tau_proto::PromptOriginator::User,
    });

    assert_eq!(
        rt.timers
            .get(&TimerKey {
                agent_id: agent,
                timer_id: "boundary".to_owned(),
            })
            .expect("timer")
            .next_fire_at(),
        Some(UnixMicros::new(1_767_254_400_000_000))
    );
}

/// Replayed daily schedule and canonical prompt facts advance the same timer to
/// the next wall-clock occurrence without waiting for live firing.
#[test]
fn replayed_daily_prompt_advances_reconstructed_schedule() {
    check_replayed_wall_clock_prompt("daily_time", "08:00", 1_767_340_800_000_000);
}

/// Replay advances past the canonical submission time, not just the first
/// match.
#[test]
fn replayed_cron_prompt_advances_reconstructed_schedule() {
    check_replayed_wall_clock_prompt("cron", "0 7,8,9 * * *", 1_767_258_000_000_000);
}

fn check_replayed_wall_clock_prompt(key: &str, value: &str, next: u64) {
    let mut rt = runtime();
    let agent = AgentId::parse("agent-one").expect("agent id");
    let started_at = UnixMicros::new(1_767_225_600_000_000); // Jan 1 00:00Z
    let start = started(
        "call-replay-wall-clock",
        agent.as_ref(),
        cbor_map(vec![
            ("action", CborValue::Text("schedule".to_owned())),
            ("timer_id", CborValue::Text("clock".to_owned())),
            (key, CborValue::Text(value.to_owned())),
            ("utc", CborValue::Bool(true)),
            ("message", CborValue::Text("wake".to_owned())),
        ]),
    );
    rt.handle_started_replay(&start, Some(started_at));
    rt.handle_result_replay(&ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: start.call_id,
        tool_name: start.tool_name,
        tool_type: ToolType::Function,
        result: CborValue::Text("ok".to_owned()),
        provider_content: Vec::new(),
        kind: ToolResultKind::Final,
        display: None,
        originator: tau_proto::PromptOriginator::User,
    });
    rt.handle_prompt_replay(
        &AgentPromptSubmitted {
            internal_content: None,
            delayed: false,
            inference_activation: false,
            agent_id: agent.clone(),
            text: "Timer `clock` fired: wake".to_owned(),
            trusted_internal_spans: Vec::new(),
            message_class: PromptMessageClass::Internal,
            internal_kind: None,
            originator: tau_proto::PromptOriginator::User,
            submission_source: PromptSubmissionSource::HarnessInternal,
            display_name: None,
            ctx_id: Some("timer:clock:1".to_owned()),
        },
        Some(UnixMicros::new(1_767_254_400_000_000)),
    );

    assert_eq!(
        rt.timers
            .get(&TimerKey {
                agent_id: agent,
                timer_id: "clock".to_owned(),
            })
            .expect("timer")
            .next_fire_at(),
        Some(UnixMicros::new(next))
    );
}

/// Both canonical replay paths accept legacy timer fire producers, but UI
/// input and delegated tasks cannot retire a timer through a correlation ID.
#[test]
fn timer_prompt_replay_accepts_only_legacy_timer_sources() {
    let owner = tau_proto::ExtensionName::parse("std-utils").expect("instance name");
    let renamed_from = tau_proto::ExtensionName::parse("old-utils").expect("old instance name");
    let cases = [
        (PromptSubmissionSource::HumanUi, false),
        (PromptSubmissionSource::DelegatedTask, false),
        (PromptSubmissionSource::HarnessInternal, true),
        (
            PromptSubmissionSource::Extension {
                name: renamed_from,
                timer_fired: true,
            },
            true,
        ),
        (
            PromptSubmissionSource::Extension {
                name: owner.clone(),
                timer_fired: false,
            },
            true,
        ),
        (
            PromptSubmissionSource::Extension {
                name: owner,
                timer_fired: true,
            },
            true,
        ),
    ];
    for (source, applies) in cases {
        for steered in [false, true] {
            for interval in [None, Some(60)] {
                let input = configured_input(CborValue::Map(Vec::new()), Default::default(), []);
                let mut replay = TauExtensionRunner::new(UtilsExtension)
                    .start_manual_loop(Cursor::new(input), SharedWriter::default(), runtime())
                    .expect("start timer replay runtime");
                let started_at = UnixMicros::new(0);
                let deadline = add_seconds(started_at, 10);
                let mut arguments = vec![
                    ("action", text_result("schedule".into())),
                    ("timer_id", text_result("wake".into())),
                    ("message", text_result("wake".into())),
                    ("delay_seconds", CborValue::Integer(10.into())),
                ];
                if let Some(seconds) = interval {
                    arguments.push(("interval_seconds", CborValue::Integer(seconds.into())));
                }
                let mut start = started("schedule-wake", "agent-one", cbor_map(arguments));
                let key = TimerKey {
                    agent_id: start.agent_id.clone(),
                    timer_id: "wake".to_owned(),
                };
                let mut result = ToolResult {
                    call_id: start.call_id.clone(),
                    tool_name: start.tool_name.clone(),
                    captured_output: None,
                    presentation: Default::default(),
                    tool_type: ToolType::Function,
                    result: text_result("ok".into()),
                    provider_content: Vec::new(),
                    kind: ToolResultKind::Final,
                    display: None,
                    originator: tau_proto::PromptOriginator::User,
                };
                let prompt = AgentPromptSteered {
                    internal_content: None,
                    delayed: false,
                    self_compaction_terminal: None,
                    inference_activation: false,
                    submission_source: source.clone(),
                    agent_id: key.agent_id.clone(),
                    text: "Timer `wake` fired: wake".to_owned(),
                    trusted_internal_spans: Vec::new(),
                    message_class: PromptMessageClass::Internal,
                    internal_kind: None,
                    ctx_id: Some("timer:wake:1".to_owned()),
                };
                let prompt_event = if steered {
                    Event::AgentPromptSteered(prompt)
                } else {
                    Event::AgentPromptSubmitted(submitted_prompt_from_steered(&prompt))
                };
                for (at, event) in [
                    (started_at, Event::ToolStarted(start.clone())),
                    (started_at, Event::ToolResult(result.clone())),
                    (deadline, prompt_event),
                ] {
                    handle_delivery(&mut replay, HarnessOutputMessage::deliver_replay(at, event))
                        .expect("deliver replay fact");
                }
                let actual = replay
                    .state()
                    .timers
                    .get(&key)
                    .map(|timer| (timer.next_fire_at(), timer.fired_count));
                let expected = match (applies, interval) {
                    (true, Some(seconds)) => Some((Some(add_seconds(deadline, seconds)), 1)),
                    (true, None) => None,
                    (false, _) => Some((Some(deadline), 0)),
                };
                assert_eq!(
                    actual, expected,
                    "{source:?}, steered={steered}, interval={interval:?}"
                );
                if applies && interval.is_none() {
                    // Older journals can reuse the ID after an unmarked fire.
                    // Restore the replacement rather than reviving the
                    // original.
                    start.call_id = ToolCallId::new("reschedule-wake");
                    result.call_id = start.call_id.clone();
                    let rescheduled_at = add_seconds(deadline, 30);
                    for event in [Event::ToolStarted(start), Event::ToolResult(result)] {
                        handle_delivery(
                            &mut replay,
                            HarnessOutputMessage::deliver_replay(rescheduled_at, event),
                        )
                        .expect("replay same-ID replacement");
                    }
                    assert_eq!(
                        replay
                            .state()
                            .timers
                            .get(&key)
                            .and_then(TimerEntry::next_fire_at),
                        Some(add_seconds(rescheduled_at, 10)),
                        "{source:?}, steered={steered}"
                    );
                }
                replay.finish().expect("finish timer replay");
            }
        }
    }
}

/// Live timer calls mark their owning agent fireable after catch-up
/// released them.
#[test]
fn live_timer_schedule_can_fire_without_prior_boundary() {
    let mut rt = runtime();
    let agent = AgentId::parse("agent-one").expect("agent id");
    let args = cbor_map(vec![
        ("action", CborValue::Text("schedule".to_owned())),
        ("timer_id", CborValue::Text("live".to_owned())),
        ("delay_seconds", CborValue::Integer(10.into())),
        ("message", CborValue::Text("wake".to_owned())),
    ]);
    let invoke = started("call-live", agent.as_ref(), args);

    rt.handle_live_tool(&invoke, UnixMicros::new(0))
        .expect("live schedule");

    let fires = rt.collect_due(UnixMicros::new(12_000_000));
    assert_eq!(fires.len(), 1);
    assert_eq!(fires[0].ctx_id, "timer:live:1");
}

/// Final session shutdown clears session-scoped timer state before exit.
#[test]
fn session_lifecycle_clears_session_scoped_timers() {
    let mut rt = runtime();
    let agent = AgentId::parse("agent-one").expect("agent id");
    rt.replay_complete_agents.insert(agent.clone());
    schedule_timer(
        &mut rt,
        &agent,
        ScheduleArgs {
            timer_id: "old".to_owned(),
            timing: ScheduleTiming::Relative {
                delay_seconds: 10,
                interval_seconds: None,
            },
            message: "wake".to_owned(),
        },
        UnixMicros::new(0),
    )
    .expect("schedule");

    rt.clear_session_state();

    assert!(rt.collect_due(UnixMicros::new(20_000_000)).is_empty());
    assert!(rt.timers.is_empty());
    assert!(rt.replay_complete_agents.is_empty());
}

/// Unloaded agents are not fireable again until a later successful replay
/// boundary.
#[test]
fn unloaded_agent_timers_are_dormant_until_replay_complete() {
    let mut rt = runtime();
    let agent = AgentId::parse("agent-one").expect("agent id");
    rt.replay_complete_agents.insert(agent.clone());
    schedule_timer(
        &mut rt,
        &agent,
        ScheduleArgs {
            timer_id: "dormant".to_owned(),
            timing: ScheduleTiming::Relative {
                delay_seconds: 10,
                interval_seconds: None,
            },
            message: "wake".to_owned(),
        },
        UnixMicros::new(0),
    )
    .expect("schedule");

    rt.unload_agent(&agent);

    assert!(rt.collect_due(UnixMicros::new(20_000_000)).is_empty());
    rt.replay_complete_agents.insert(agent.clone());
    assert_eq!(rt.collect_due(UnixMicros::new(20_000_000)).len(), 1);
}

/// Errored replay boundaries discard restored timers so later live calls do
/// not unlock them.
#[test]
fn errored_replay_drops_restored_timers_before_later_live_call() {
    let mut rt = runtime();
    let agent = AgentId::parse("agent-one").expect("agent id");
    schedule_timer(
        &mut rt,
        &agent,
        ScheduleArgs {
            timer_id: "bad-restore".to_owned(),
            timing: ScheduleTiming::Relative {
                delay_seconds: 10,
                interval_seconds: None,
            },
            message: "wake".to_owned(),
        },
        UnixMicros::new(0),
    )
    .expect("restore schedule");
    rt.complete_agent_replay(&AgentReplayComplete {
        timer_presets_pending: false,
        agent_id: agent.clone(),
        session_id: None,
        error: Some("corrupt agent log".to_owned()),
    })
    .expect("errored boundary");
    let list_args = cbor_map(vec![("action", CborValue::Text("list".to_owned()))]);
    let live = started("call-live-list", agent.as_ref(), list_args);

    rt.handle_live_tool(&live, UnixMicros::new(20_000_000))
        .expect("live list");

    assert!(rt.collect_due(UnixMicros::new(20_000_000)).is_empty());
}

/// Scheduling keeps duplicate ids distinct from exact per-agent and session
/// capacity boundaries, so no accepted timer is implicitly replaced or lost.
#[test]
fn schedule_rejects_duplicate_ids_and_enforces_capacity_boundaries() {
    let mut rt = runtime();
    let agents = ["agent-one", "agent-two", "agent-three", "agent-four"]
        .map(|id| AgentId::parse(id).expect("agent id"));
    let args = |timer_id| ScheduleArgs {
        timer_id,
        timing: ScheduleTiming::Relative {
            delay_seconds: 10,
            interval_seconds: None,
        },
        message: "wake".to_owned(),
    };

    schedule_timer(
        &mut rt,
        &agents[0],
        args("same".to_owned()),
        UnixMicros::new(0),
    )
    .expect("first schedule");
    assert_eq!(
        schedule_timer(
            &mut rt,
            &agents[0],
            args("same".to_owned()),
            UnixMicros::new(0),
        )
        .expect_err("duplicate id"),
        "timer `same` is already active; cancel it before scheduling a replacement"
    );

    for timer_index in 1..MAX_TIMERS_PER_AGENT {
        schedule_timer(
            &mut rt,
            &agents[0],
            args(format!("timer-0-{timer_index}")),
            UnixMicros::new(0),
        )
        .expect("timer within per-agent capacity");
    }
    assert_eq!(
        schedule_timer(
            &mut rt,
            &agents[0],
            args("per-agent-over".to_owned()),
            UnixMicros::new(0),
        )
        .expect_err("per-agent capacity"),
        format!("timer limit exceeded: at most {MAX_TIMERS_PER_AGENT} active timers per agent")
    );
    let mut remaining = MAX_TIMERS_TOTAL - rt.timers.len();
    for (agent_index, agent) in agents.iter().enumerate().skip(1) {
        let timer_count = remaining.min(MAX_TIMERS_PER_AGENT);
        for timer_index in 0..timer_count {
            schedule_timer(
                &mut rt,
                agent,
                args(format!("timer-{agent_index}-{timer_index}")),
                UnixMicros::new(0),
            )
            .expect("timer within session capacity");
        }
        remaining -= timer_count;
        if remaining == 0 {
            break;
        }
    }
    assert_eq!(remaining, 0, "four agents must reach the session capacity");
    assert_eq!(rt.timers.len(), MAX_TIMERS_TOTAL);
    assert_eq!(
        schedule_timer(
            &mut rt,
            &AgentId::parse("agent-five").expect("agent id"),
            args("session-over".to_owned()),
            UnixMicros::new(0),
        )
        .expect_err("session capacity"),
        format!("timer limit exceeded: at most {MAX_TIMERS_TOTAL} active timers per session")
    );
}

/// Daily timer display and list output state the wall clock and whether it uses
/// UTC, instead of presenting it as a drifting fixed interval.
#[test]
fn timer_display_and_list_summarize_daily_utc_schedule() {
    let args = cbor_map(vec![
        ("action", CborValue::Text("schedule".to_owned())),
        ("timer_id", CborValue::Text("agenda".to_owned())),
        ("daily_time", CborValue::Text("08:00".to_owned())),
        ("utc", CborValue::Bool(true)),
        ("message", CborValue::Text("prepare agenda".to_owned())),
    ]);
    assert_eq!(
        timer_display_args(&args, "call-daily"),
        "schedule agenda daily at 08:00 UTC"
    );

    let mut rt = runtime();
    let agent = AgentId::parse("agent-one").expect("agent id");
    schedule_timer(
        &mut rt,
        &agent,
        ScheduleArgs {
            timer_id: "agenda".to_owned(),
            timing: ScheduleTiming::WallClock(WallClockSchedule::Daily(
                DailySchedule::parse("08:00", WallClockZone::Utc).expect("daily schedule"),
            )),
            message: "prepare agenda".to_owned(),
        },
        UnixMicros::new(1_767_254_400_000_000),
    )
    .expect("schedule");
    assert_eq!(
        rendered(
            &rt.list_timers(&agent, UnixMicros::new(1_767_254_400_000_000))
                .result
        ),
        "count: 1\nformat: timer_id: deadline, recurrence\n\nagenda: due in 86400s, daily at 08:00 UTC"
    );
}

/// Terminal timer displays must make each successful action useful in compact
/// history without changing its model-visible result. This covers scheduled,
/// cancelled, absent, and listed timer lifecycle outcomes deterministically.
#[test]
fn timer_completion_display_summarizes_successful_action_outcomes() {
    let mut rt = runtime();
    let agent = "agent-one";
    let schedule = started(
        "call-schedule",
        agent,
        cbor_map(vec![
            ("action", CborValue::Text("schedule".to_owned())),
            ("timer_id", CborValue::Text("standup".to_owned())),
            ("delay_seconds", CborValue::Integer(600.into())),
            ("interval_seconds", CborValue::Integer(3600.into())),
            ("message", CborValue::Text("join the call".to_owned())),
        ]),
    );
    let scheduled = rt
        .handle_live_tool(&schedule, UnixMicros::new(0))
        .expect("schedule");
    assert_eq!(rendered(&scheduled.result), "");
    assert_eq!(scheduled.display.args, "schedule standup in 10m every 1h");
    assert!(scheduled.display.info_chips.is_empty());
    assert_eq!(
        scheduled.display.payload,
        Some(tau_proto::ToolUsePayload::Text {
            text: "join the call".to_owned(),
        })
    );

    let list = started(
        "call-list",
        agent,
        cbor_map(vec![("action", CborValue::Text("list".to_owned()))]),
    );
    let listed = rt
        .handle_live_tool(&list, UnixMicros::new(0))
        .expect("list");
    assert_eq!(
        rendered(&listed.result),
        "count: 1\nformat: timer_id: deadline, recurrence\n\nstandup: due in 0s, repeats every 3600s"
    );
    assert_eq!(listed.display.args, "list");
    assert_eq!(listed.display.stats.matches, Some(1));
    assert!(listed.display.info_chips.is_empty());
    assert!(listed.display.payload.is_none());

    let cancel = started(
        "call-cancel",
        agent,
        cbor_map(vec![
            ("action", CborValue::Text("cancel".to_owned())),
            ("timer_id", CborValue::Text("standup".to_owned())),
        ]),
    );
    let cancelled = rt
        .handle_live_tool(&cancel, UnixMicros::new(0))
        .expect("cancel");
    assert_eq!(rendered(&cancelled.result), "");
    assert_eq!(cancelled.display.args, "cancel standup");
    assert!(cancelled.display.info_chips.is_empty());
    assert!(cancelled.display.payload.is_none());

    let absent = rt
        .handle_live_tool(&cancel, UnixMicros::new(0))
        .expect("cancel absent timer");
    assert_eq!(rendered(&absent.result), "");
    assert_eq!(absent.display.info_chips, ["not active"]);

    let empty = rt
        .handle_live_tool(&list, UnixMicros::new(0))
        .expect("empty list");
    assert_eq!(
        rendered(&empty.result),
        "count: 0\nformat: timer_id: deadline, recurrence"
    );
    assert_eq!(empty.display.stats.matches, Some(0));
    if let Ok(directory) = std::env::var("TAU_TOOL_UI_FIXTURE_DIR") {
        std::fs::write(Path::new(&directory).join("timer.json"),
            serde_json::to_vec_pretty(&serde_json::json!([
                {"case":"timer-scheduled-reminder", "tool_name":"timer", "display":scheduled.display},
                {"case":"timer-list-intentionally-body-free", "tool_name":"timer", "display":listed.display},
                {"case":"timer-cancel-intentionally-body-free", "tool_name":"timer", "display":cancelled.display},
            ])).expect("serialize samples")).expect("write samples");
    }
}

/// Actual compact receipts must restore the same active timer map as live
/// actions, including generated ids, one-shot lists, and idempotent
/// cancellation.
#[test]
fn compact_timer_receipts_replay_live_mutations() {
    let mut live = runtime();
    let mut replay = runtime();
    let now = UnixMicros::new(0);
    let schedule = started(
        "generated",
        "agent-one",
        cbor_map(vec![
            ("action", text_result("schedule".to_owned())),
            ("delay_seconds", CborValue::Integer(10.into())),
            ("message", text_result("wake".to_owned())),
        ]),
    );
    let scheduled = live.handle_live_tool(&schedule, now).expect("schedule");
    let timer_id = tau_proto::cbor_text_field(&scheduled.result, "timer_id")
        .expect("generated id is essential for cancellation");
    assert_eq!(timer_id, "generated");
    assert_eq!(rendered(&scheduled.result), "timer_id: generated");
    let list = started(
        "list",
        "agent-one",
        cbor_map(vec![("action", text_result("list".to_owned()))]),
    );
    let cancel = started(
        "cancel",
        "agent-one",
        cbor_map(vec![
            ("action", text_result("cancel".to_owned())),
            ("timer_id", text_result(timer_id)),
        ]),
    );
    let listed = live.handle_live_tool(&list, now).expect("list");
    assert_eq!(
        rendered(&listed.result),
        "count: 1\nformat: timer_id: deadline, recurrence\n\ngenerated: due in 0s, one-shot"
    );
    let cancelled = live.handle_live_tool(&cancel, now).expect("cancel");
    let mut absent_call = cancel.clone();
    absent_call.call_id = ToolCallId::new("cancel-absent");
    let absent = live
        .handle_live_tool(&absent_call, now)
        .expect("cancel absent");
    for (invoke, completion, expected_count) in [
        (schedule, scheduled, 1),
        (list, listed, 1),
        (cancel, cancelled, 0),
        (absent_call, absent, 0),
    ] {
        replay.handle_started_replay(&invoke, Some(now));
        replay.handle_result_replay(&ToolResult {
            captured_output: None,
            presentation: Default::default(),
            call_id: invoke.call_id,
            tool_name: invoke.tool_name,
            tool_type: ToolType::Function,
            result: completion.result,
            provider_content: Vec::new(),
            kind: ToolResultKind::Final,
            display: None,
            originator: invoke.originator,
        });
        assert_eq!(replay.timers.len(), expected_count);
        assert!(replay.pending_invocations.is_empty());
    }
    assert!(live.timers.is_empty());
}

/// Timer display args do not echo unknown actions or unsafe timer ids.
#[test]
fn timer_display_args_do_not_echo_untrusted_fields() {
    let unknown = cbor_map(vec![(
        "action",
        CborValue::Text("bad action with lots of text".to_owned()),
    )]);
    let unsafe_schedule = cbor_map(vec![
        ("action", CborValue::Text("schedule".to_owned())),
        ("timer_id", CborValue::Text("../unsafe".to_owned())),
        ("delay_seconds", CborValue::Integer(600.into())),
        ("interval_seconds", CborValue::Integer(3600.into())),
    ]);

    assert_eq!(timer_display_args(&unknown, "call-1"), "");
    assert_eq!(
        timer_display_args(&unsafe_schedule, "call-1"),
        "schedule in 10m every 1h"
    );
}

/// Timer validation accepts exactly the path-safe identifier boundary and
/// rejects each invalid grammar or size class with its stable error.
#[test]
fn timer_id_validation_enforces_boundaries() {
    let action_args = |action: &str, timer_id: String| {
        let mut entries = vec![
            ("action", CborValue::Text(action.to_owned())),
            ("timer_id", CborValue::Text(timer_id)),
        ];
        if action == "schedule" {
            entries.extend([
                ("delay_seconds", CborValue::Integer(10.into())),
                ("message", CborValue::Text("hello".to_owned())),
            ]);
        }
        cbor_map(entries)
    };

    for (action, timer_id, expected) in [
        (
            "schedule",
            String::new(),
            format!("timer_id must be 1..={MAX_TIMER_ID_BYTES} bytes"),
        ),
        (
            "cancel",
            String::new(),
            format!("timer_id must be 1..={MAX_TIMER_ID_BYTES} bytes"),
        ),
        (
            "schedule",
            "../bad".to_owned(),
            "timer_id must contain only ASCII letters, digits, '_' or '-'".to_owned(),
        ),
        (
            "schedule",
            "bad/id".to_owned(),
            "timer_id must contain only ASCII letters, digits, '_' or '-'".to_owned(),
        ),
        (
            "schedule",
            "bad.id".to_owned(),
            "timer_id must contain only ASCII letters, digits, '_' or '-'".to_owned(),
        ),
        (
            "schedule",
            "é".to_owned(),
            "timer_id must contain only ASCII letters, digits, '_' or '-'".to_owned(),
        ),
        (
            "schedule",
            "x".repeat(MAX_TIMER_ID_BYTES + 1),
            format!("timer_id must be 1..={MAX_TIMER_ID_BYTES} bytes"),
        ),
        (
            "cancel",
            "x".repeat(MAX_TIMER_ID_BYTES + 1),
            format!("timer_id must be 1..={MAX_TIMER_ID_BYTES} bytes"),
        ),
    ] {
        assert_eq!(
            parse_action(&action_args(action, timer_id), "call-1").expect_err("invalid timer id"),
            expected
        );
    }

    let max_id = format!("Az09_-{}", "x".repeat(MAX_TIMER_ID_BYTES - 6));
    assert!(parse_action(&action_args("schedule", max_id.clone()), "call-1").is_ok());
    assert!(parse_action(&action_args("cancel", max_id), "call-1").is_ok());
}

/// Timer validation retains the byte limit omitted from the model-visible
/// schema.
#[test]
fn schedule_validation_enforces_message_byte_limit() {
    let schedule_args = |message| {
        cbor_map(vec![
            ("action", CborValue::Text("schedule".to_owned())),
            ("delay_seconds", CborValue::Integer(10.into())),
            ("message", CborValue::Text(message)),
        ])
    };
    let bytes_per_character = "é".len();
    let character_limit = MAX_MESSAGE_BYTES / bytes_per_character;
    let at_limit = "é".repeat(character_limit);
    let oversized = "é".repeat(character_limit + 1);

    assert_eq!(at_limit.len(), MAX_MESSAGE_BYTES);
    assert!(parse_action(&schedule_args(at_limit), "call-1").is_ok());
    assert!(oversized.chars().count() < MAX_MESSAGE_BYTES);
    assert_eq!(
        parse_action(&schedule_args(oversized), "call-1").expect_err("oversized message"),
        format!("message must be 1..={MAX_MESSAGE_BYTES} bytes")
    );
}

fn papercut_started(call_id: &str, agent: &str, report: &str) -> ToolStarted {
    ToolStarted {
        model_visible_name: None,
        parent_call_id: None,
        invocation_policy: tau_proto::ToolInvocationPolicy::default(),
        call_id: tau_proto::ToolCallId::new(call_id),
        tool_name: tau_proto::ToolName::new(PAPERCUT_TOOL_NAME),
        arguments: cbor_map(vec![("report", CborValue::Text(report.to_owned()))]),
        agent_id: AgentId::parse(agent).expect("agent id"),
        originator: tau_proto::PromptOriginator::User,
    }
}

/// Ensures papercuts default on, retain an explicit false opt-out, and present
/// separate behavioral guidance and tool invocation details.
#[test]
fn papercut_config_defaults_on_and_gates_visibility_and_prompt() {
    let default: UtilsConfig =
        serde_json::from_value(serde_json::json!({})).expect("default config");
    let disabled: UtilsConfig = serde_json::from_value(serde_json::json!({
        "papercut": {"enable": false}
    }))
    .expect("disabled config");
    let enabled: UtilsConfig = serde_json::from_value(serde_json::json!({
        "papercut": {"enable": true}
    }))
    .expect("enabled config");

    assert!(default.papercut.enable);
    assert!(!default.papercut_history.enable);
    assert!(!disabled.papercut.enable);
    assert!(enabled.papercut.enable);
    assert_eq!(tool_registrations(false, false, None).len(), 2);
    assert_eq!(tool_registrations(true, false, None).len(), 3);
    let history = tool_registrations(false, true, None);
    assert_eq!(history.len(), 5);
    for name in [
        PAPERCUT_LIST_TOOL_NAME,
        PAPERCUT_READ_TOOL_NAME,
        PAPERCUT_ARCHIVE_TOOL_NAME,
    ] {
        let tool = history
            .iter()
            .find(|registration| registration.tool.name.as_str() == name)
            .expect("history registration");
        assert!(!tool.tool.enabled_by_default);
        if name == PAPERCUT_LIST_TOOL_NAME {
            // The harness recognizes this registration (including its group)
            // to preserve the rendered snapshot receipt in a single string.
            assert_eq!(name, "papercut_list");
            assert_eq!(tool.tool.exec_signature.as_deref(), Some("() -> str"));
        }
        assert_eq!(
            tool.tool_group
                .as_ref()
                .expect("history group")
                .name
                .as_str(),
            "papercut_history"
        );
        assert_eq!(
            tool.tool.parameters.as_ref().expect("empty arguments")["additionalProperties"],
            false
        );
    }
    let registrations = tool_registrations(true, false, None);
    let papercut = registrations
        .iter()
        .find(|registration| registration.tool.name.as_str() == PAPERCUT_TOOL_NAME)
        .expect("enabled papercut registration");
    assert!(papercut.tool.enabled_by_default);
    assert!(papercut.prompt_fragment.is_some());
    assert_eq!(
        papercut.tool.description.as_deref(),
        Some("Append a report to the local papercut log.")
    );
}

/// Ensures empty built-in configuration enables papercuts while an explicit
/// false override removes its prefixed declaration before `Ready`.
#[test]
fn papercut_runtime_startup_defaults_on_and_honors_false_override() {
    let default = run_default_frames([]);
    let disabled = startup_frames(false);
    let enabled = startup_frames(true);

    assert_eq!(
        declared_tool_names(&default),
        [
            "work_timer",
            "work_read_image",
            "work_papercut",
            "work_read_audio"
        ]
    );
    assert_eq!(
        declared_tool_names(&disabled),
        ["work_timer", "work_read_image", "work_read_audio"]
    );
    assert_eq!(
        declared_tool_names(&enabled),
        [
            "work_timer",
            "work_read_image",
            "work_papercut",
            "work_read_audio"
        ]
    );
    for frames in [&disabled, &enabled] {
        let ready = frames
            .iter()
            .position(|frame| matches!(frame, HarnessInputMessage::Ready(_)))
            .expect("ready");
        assert!(
            frames[..ready]
                .iter()
                .any(|frame| matches!(frame, HarnessInputMessage::Subscribe(_)))
        );
        let last_declaration = frames
            .iter()
            .rposition(|frame| {
                matches!(
                    frame,
                    HarnessInputMessage::Emit(emit)
                        if matches!(emit.event.as_ref(), Event::ToolRegistrationDeclared(_))
                )
            })
            .expect("tool declaration");
        assert!(last_declaration < ready);
    }
}

/// Locks the blob-key schema, independent policy tag, and foreground-only
/// typed-image declaration at the utility ownership boundary.
#[test]
fn read_image_registration_uses_blob_reference_and_image_route_gating() {
    let tool = read_image_tool_spec();
    assert_eq!(tool.provider_scope, None);
    assert_eq!(
        tool.background_support,
        Some(tau_proto::BackgroundSupport::Never)
    );
    assert_eq!(
        tool.tags.iter().map(|tag| tag.as_str()).collect::<Vec<_>>(),
        [
            "blob:read:image",
            "provider-content:image",
            tau_proto::TURN_DATA_FETCH_TOOL_TAG,
        ]
    );
    let parameters = tool.parameters.expect("parameters");
    assert_eq!(parameters["required"], serde_json::json!(["key"]));
    assert!(parameters["properties"].get("path").is_none());
    assert_eq!(
        parameters["properties"]["key"]["pattern"],
        tau_proto::BLOB_ARGUMENT_PATTERN
    );
    assert_eq!(
        parameters["properties"]["mode"]["enum"],
        serde_json::json!(["high", "overview"])
    );
}

/// Exercises the real utility protocol loop from blob-key invocation
/// through verified download, bounded preparation, and one typed terminal.
#[cfg(unix)]
#[test]
fn read_image_downloads_verified_blob_and_reports_typed_image() {
    use std::io::BufReader;
    use std::os::unix::net::UnixStream;
    use std::thread;

    let source = image::DynamicImage::new_rgb8(4, 3);
    let mut encoded = Cursor::new(Vec::new());
    source
        .write_to(&mut encoded, image::ImageFormat::Png)
        .expect("encode PNG");
    let bytes = encoded.into_inner();
    let key =
        tau_proto::BlobKey::from_digest(blake3::hash(&bytes).to_hex().as_str()).expect("blob key");
    let descriptor =
        tau_proto::BlobDescriptor::new(key.clone(), bytes.len() as u64).expect("descriptor");

    let (harness, extension) = UnixStream::pair().expect("socket pair");
    let extension_reader = extension.try_clone().expect("clone extension socket");
    let done =
        thread::spawn(move || run(extension_reader, extension).map_err(|error| error.to_string()));
    let harness_reader = harness.try_clone().expect("clone harness socket");
    let mut reader = HarnessInputReader::new(BufReader::new(harness_reader));
    let mut writer = HarnessOutputWriter::new(harness);

    writer
        .write_message(&HarnessOutputMessage::Configure(Configure {
            purpose: tau_proto::ConfigurePurpose::Runtime,
            blob_limits: Default::default(),
            harness_protocol_version: None,
            tool_prefix: Some(tau_proto::ToolNamePrefix::parse("work").expect("prefix")),
            instance_name: tau_proto::ExtensionName::parse("std-utils").expect("instance"),
            config: cbor_map(vec![(
                "papercut",
                cbor_map(vec![("enable", CborValue::Bool(false))]),
            )]),
            state_dir: None,
            secrets: BTreeMap::new(),
            absent_optional_secrets: Default::default(),
            settings_files: Default::default(),
        }))
        .expect("configure");
    writer.flush().expect("flush configure");
    loop {
        let frame = reader
            .read_message()
            .expect("startup frame")
            .expect("startup");
        if matches!(frame, HarnessInputMessage::Ready(_)) {
            break;
        }
    }

    let session_id = tau_proto::SessionId::parse("session-image").expect("session");
    writer
        .write_message(&HarnessOutputMessage::Deliver(
            tau_proto::EventDelivery::live(
                UnixMicros::new(1),
                Event::SessionStarted(tau_proto::SessionStarted {
                    session_id: session_id.clone(),
                    reason: tau_proto::SessionStartReason::Initial,
                }),
            ),
        ))
        .expect("session");
    writer
        .write_message(&HarnessOutputMessage::Deliver(
            tau_proto::EventDelivery::live(
                UnixMicros::new(2),
                Event::ToolStarted(ToolStarted {
                    model_visible_name: None,
                    parent_call_id: None,
                    invocation_policy: Default::default(),
                    call_id: ToolCallId::new("image-call"),
                    tool_name: tau_proto::ToolName::new("work_read_image"),
                    arguments: cbor_map(vec![("key", CborValue::Text(key.to_string()))]),
                    agent_id: AgentId::parse("agent-image").expect("agent"),
                    originator: tau_proto::PromptOriginator::User,
                }),
            ),
        ))
        .expect("tool start");
    writer.flush().expect("flush start");

    let mut saw_progress = false;
    let open = loop {
        let frame = reader
            .read_message()
            .expect("request")
            .expect("request frame");
        match frame {
            HarnessInputMessage::BlobRequest(request) => break request,
            HarnessInputMessage::Emit(emit) => {
                if let Event::ToolProgressReported(progress) = *emit.event {
                    assert_eq!(progress.call_id.as_str(), "image-call");
                    assert!(progress.message.is_none() && progress.progress.is_none());
                    let display = progress.display.expect("image progress display");
                    assert_eq!(display.args, tau_proto::blob_uri(&key));
                    assert_eq!(display.status, ToolUseStatus::InProgress);
                    assert!(display.stats.is_empty());
                    saw_progress = true;
                }
            }
            _ => {}
        }
    };
    assert!(saw_progress, "progress precedes the first blob request");
    assert_eq!(open.expected_session_id, session_id);
    assert!(matches!(open.op, tau_proto::BlobOp::Open { .. }));
    writer
        .write_message(&HarnessOutputMessage::BlobResult(Box::new(
            tau_proto::BlobResult {
                request_id: open.request_id,
                result: Ok(tau_proto::BlobValue::Opened {
                    read: tau_proto::BlobReadId::parse("read-image").expect("read id"),
                    descriptor,
                }),
            },
        )))
        .expect("open result");
    writer.flush().expect("flush open");

    let read = loop {
        let frame = reader.read_message().expect("read request").expect("frame");
        if let HarnessInputMessage::BlobRequest(request) = frame {
            break request;
        }
    };
    assert!(matches!(read.op, tau_proto::BlobOp::Read { offset: 0, .. }));
    writer
        .write_message(&HarnessOutputMessage::BlobResult(Box::new(
            tau_proto::BlobResult {
                request_id: read.request_id,
                result: Ok(tau_proto::BlobValue::Chunk {
                    offset: 0,
                    bytes: bytes.clone(),
                    eof: true,
                }),
            },
        )))
        .expect("read result");
    writer.flush().expect("flush read");

    let close = loop {
        let frame = reader
            .read_message()
            .expect("close request")
            .expect("frame");
        if let HarnessInputMessage::BlobRequest(request) = frame {
            break request;
        }
    };
    assert!(matches!(close.op, tau_proto::BlobOp::Close { .. }));
    writer
        .write_message(&HarnessOutputMessage::BlobResult(Box::new(
            tau_proto::BlobResult {
                request_id: close.request_id,
                result: Ok(tau_proto::BlobValue::Done),
            },
        )))
        .expect("close result");
    writer.flush().expect("flush close");

    let result = loop {
        let frame = reader.read_message().expect("terminal").expect("frame");
        let HarnessInputMessage::Emit(emit) = frame else {
            continue;
        };
        if let Event::ToolResultReported(result) = *emit.event {
            break result;
        }
    };
    assert_eq!(result.call_id.as_str(), "image-call");
    let display = result.display.expect("image result display");
    assert_eq!(display.args, tau_proto::blob_uri(&key));
    assert_eq!(display.status, ToolUseStatus::Success);
    assert_eq!(display.info_chips, ["4x3"]);
    assert!(matches!(
        result.provider_content.as_slice(),
        [tau_proto::ToolResultContentPart::Image(_)]
    ));

    for index in 0..=crate::blob_image::MAX_ACTIVE_READS {
        send_read_image_start(
            &mut writer,
            &key,
            &format!("bounded-{index}"),
            10 + index as u64,
        );
    }
    writer.flush().expect("flush bounded starts");
    let mut bounded_opens = Vec::new();
    let mut saw_busy = false;
    while bounded_opens.len() < crate::blob_image::MAX_ACTIVE_READS || !saw_busy {
        match reader
            .read_message()
            .expect("bounded output")
            .expect("frame")
        {
            HarnessInputMessage::BlobRequest(request) => bounded_opens.push(request),
            HarnessInputMessage::Emit(emit) => {
                if let Event::ToolErrorReported(error) = *emit.event
                    && error.call_id.as_str() == "bounded-8"
                {
                    assert_eq!(error.message, "image-limit-exceeded");
                    let display = error.display.as_ref().expect("limited image display");
                    assert_eq!(display.args, tau_proto::blob_uri(&key));
                    assert_eq!(display.status, ToolUseStatus::Error);
                    assert_eq!(
                        tau_proto::cbor_text_field(
                            error.details.as_ref().expect("diagnostic"),
                            "body"
                        )
                        .as_deref(),
                        Some("too many active media reads")
                    );
                    saw_busy = true;
                }
            }
            _ => {}
        }
    }
    for index in 0..crate::blob_image::MAX_ACTIVE_READS {
        send_read_image_cancel(&mut writer, &format!("bounded-{index}"), 30 + index as u64);
    }
    writer.flush().expect("flush bounded cancellations");
    let mut cancelled = 0;
    while cancelled < crate::blob_image::MAX_ACTIVE_READS {
        let frame = reader
            .read_message()
            .expect("bounded cancellation")
            .expect("frame");
        if matches!(
            frame,
            HarnessInputMessage::Emit(emit)
                if matches!(*emit.event, Event::ToolCancelledReported(_))
        ) {
            cancelled += 1;
        }
    }

    send_read_image_start(&mut writer, &key, "bounded-replacement", 49);
    writer.flush().expect("flush bounded replacement");
    loop {
        let frame = reader
            .read_message()
            .expect("bounded replacement output")
            .expect("frame");
        let HarnessInputMessage::Emit(emit) = frame else {
            continue;
        };
        if let Event::ToolErrorReported(error) = *emit.event
            && error.call_id.as_str() == "bounded-replacement"
        {
            assert_eq!(error.message, "image-limit-exceeded");
            assert_eq!(
                tau_proto::cbor_text_field(error.details.as_ref().expect("diagnostic"), "body")
                    .as_deref(),
                Some("too many active media reads")
            );
            break;
        }
    }
    let bounded_descriptor =
        tau_proto::BlobDescriptor::new(key.clone(), bytes.len() as u64).expect("descriptor");
    for (index, open) in bounded_opens.iter().enumerate() {
        let result = if index + 1 == crate::blob_image::MAX_ACTIVE_READS {
            Err(tau_proto::BlobError::Unavailable)
        } else {
            Ok(tau_proto::BlobValue::Opened {
                read: tau_proto::BlobReadId::parse(format!("bounded-read-{index}"))
                    .expect("read id"),
                descriptor: bounded_descriptor.clone(),
            })
        };
        writer
            .write_message(&HarnessOutputMessage::BlobResult(Box::new(
                tau_proto::BlobResult {
                    request_id: open.request_id.clone(),
                    result,
                },
            )))
            .expect("bounded late Open result");
    }
    writer
        .write_message(&HarnessOutputMessage::BlobResult(Box::new(
            tau_proto::BlobResult {
                request_id: bounded_opens[0].request_id.clone(),
                result: Ok(tau_proto::BlobValue::Opened {
                    read: tau_proto::BlobReadId::parse("bounded-duplicate").expect("read id"),
                    descriptor: bounded_descriptor,
                }),
            },
        )))
        .expect("duplicate bounded late Open");
    writer.flush().expect("flush bounded late Opens");
    for index in 0..crate::blob_image::MAX_ACTIVE_READS - 1 {
        let close = loop {
            match reader
                .read_message()
                .expect("bounded cleanup output")
                .expect("frame")
            {
                HarnessInputMessage::BlobRequest(request) => break request,
                HarnessInputMessage::Emit(emit)
                    if matches!(
                        emit.event.as_ref(),
                        Event::ToolResultReported(result)
                            if result.call_id.as_str().starts_with("bounded-")
                    ) || matches!(
                        emit.event.as_ref(),
                        Event::ToolErrorReported(error)
                            if error.call_id.as_str().starts_with("bounded-")
                    ) || matches!(
                        emit.event.as_ref(),
                        Event::ToolCancelledReported(cancelled)
                            if cancelled.call_id.as_str().starts_with("bounded-")
                    ) =>
                {
                    panic!("late cleanup must not publish another bounded terminal");
                }
                _ => {}
            }
        };
        assert_eq!(close.expected_session_id, session_id);
        let tau_proto::BlobOp::Close { read } = close.op else {
            panic!("late successful canceled Open must only issue Close");
        };
        assert_eq!(read.as_str(), format!("bounded-read-{index}"));
    }

    send_read_image_start(&mut writer, &key, "oversized", 50);
    writer.flush().expect("flush oversized start");
    let oversized_open = loop {
        match reader
            .read_message()
            .expect("post-cleanup output")
            .expect("frame")
        {
            HarnessInputMessage::BlobRequest(request) => break request,
            HarnessInputMessage::Emit(emit)
                if matches!(
                    emit.event.as_ref(),
                    Event::ToolResultReported(result)
                        if result.call_id.as_str().starts_with("bounded-")
                ) || matches!(
                    emit.event.as_ref(),
                    Event::ToolErrorReported(error)
                        if error.call_id.as_str().starts_with("bounded-")
                ) || matches!(
                    emit.event.as_ref(),
                    Event::ToolCancelledReported(cancelled)
                        if cancelled.call_id.as_str().starts_with("bounded-")
                ) =>
            {
                panic!("late cleanup must not publish another bounded terminal");
            }
            _ => {}
        }
    };
    assert!(
        matches!(oversized_open.op, tau_proto::BlobOp::Open { .. }),
        "cleanup retirement must reclaim capacity without duplicate Close"
    );
    let oversized_descriptor = tau_proto::BlobDescriptor::new(
        key.clone(),
        (crate::read_image::MAX_SOURCE_BYTES + 1) as u64,
    )
    .expect("oversized descriptor within Blob limit");
    writer
        .write_message(&HarnessOutputMessage::BlobResult(Box::new(
            tau_proto::BlobResult {
                request_id: tau_proto::BlobRequestId::parse("stale-response").expect("request id"),
                result: Ok(tau_proto::BlobValue::Opened {
                    read: tau_proto::BlobReadId::parse("stale-read").expect("read id"),
                    descriptor: oversized_descriptor.clone(),
                }),
            },
        )))
        .expect("stale response");
    writer
        .write_message(&HarnessOutputMessage::BlobResult(Box::new(
            tau_proto::BlobResult {
                request_id: oversized_open.request_id,
                result: Ok(tau_proto::BlobValue::Opened {
                    read: tau_proto::BlobReadId::parse("oversized-read").expect("read id"),
                    descriptor: oversized_descriptor,
                }),
            },
        )))
        .expect("oversized response");
    writer.flush().expect("flush oversized response");
    let mut saw_close = false;
    let mut saw_oversized_error = false;
    while !saw_close || !saw_oversized_error {
        match reader
            .read_message()
            .expect("oversized output")
            .expect("frame")
        {
            HarnessInputMessage::BlobRequest(request) => {
                assert!(
                    matches!(request.op, tau_proto::BlobOp::Close { .. }),
                    "oversized descriptor must not issue Read"
                );
                saw_close = true;
            }
            HarnessInputMessage::Emit(emit) => {
                if let Event::ToolErrorReported(error) = *emit.event
                    && error.call_id.as_str() == "oversized"
                {
                    assert_eq!(error.message, "image-limit-exceeded");
                    assert!(
                        tau_proto::cbor_text_field(
                            error.details.as_ref().expect("diagnostic"),
                            "body"
                        )
                        .expect("oversized inspection diagnostic contains body")
                        .contains("inspection limit")
                    );
                    saw_oversized_error = true;
                }
            }
            _ => {}
        }
    }

    send_read_image_start(&mut writer, &key, "cancel-open", 55);
    writer.flush().expect("flush cancellable start");
    let cancellable_open = next_blob_request(&mut reader);
    let cancellable_descriptor =
        tau_proto::BlobDescriptor::new(key.clone(), bytes.len() as u64).expect("descriptor");
    writer
        .write_message(&HarnessOutputMessage::BlobResult(Box::new(
            tau_proto::BlobResult {
                request_id: cancellable_open.request_id,
                result: Ok(tau_proto::BlobValue::Opened {
                    read: tau_proto::BlobReadId::parse("cancellable-read").expect("read id"),
                    descriptor: cancellable_descriptor,
                }),
            },
        )))
        .expect("cancellable open");
    writer.flush().expect("flush cancellable open");
    let stale_read = next_blob_request(&mut reader);
    send_read_image_cancel(&mut writer, "cancel-open", 56);
    writer.flush().expect("flush open cancellation");
    let mut saw_cancel_close = false;
    let mut saw_cancel_terminal = false;
    while !saw_cancel_close || !saw_cancel_terminal {
        match reader
            .read_message()
            .expect("open cancellation output")
            .expect("frame")
        {
            HarnessInputMessage::BlobRequest(request) => {
                assert!(matches!(request.op, tau_proto::BlobOp::Close { .. }));
                saw_cancel_close = true;
            }
            HarnessInputMessage::Emit(emit) => {
                if let Event::ToolCancelledReported(cancelled) = *emit.event
                    && cancelled.call_id.as_str() == "cancel-open"
                {
                    saw_cancel_terminal = true;
                }
            }
            _ => {}
        }
    }
    writer
        .write_message(&HarnessOutputMessage::BlobResult(Box::new(
            tau_proto::BlobResult {
                request_id: stale_read.request_id,
                result: Ok(tau_proto::BlobValue::Chunk {
                    offset: 0,
                    bytes: bytes.clone(),
                    eof: true,
                }),
            },
        )))
        .expect("stale read response");

    send_read_image_start(&mut writer, &key, "cancel-race", 60);
    writer.flush().expect("flush race start");
    let race_open = next_blob_request(&mut reader);
    let race_descriptor =
        tau_proto::BlobDescriptor::new(key.clone(), bytes.len() as u64).expect("descriptor");
    writer
        .write_message(&HarnessOutputMessage::BlobResult(Box::new(
            tau_proto::BlobResult {
                request_id: race_open.request_id,
                result: Ok(tau_proto::BlobValue::Opened {
                    read: tau_proto::BlobReadId::parse("race-read").expect("read id"),
                    descriptor: race_descriptor,
                }),
            },
        )))
        .expect("race open");
    writer.flush().expect("flush race open");
    let race_read = next_blob_request(&mut reader);
    writer
        .write_message(&HarnessOutputMessage::BlobResult(Box::new(
            tau_proto::BlobResult {
                request_id: race_read.request_id,
                result: Ok(tau_proto::BlobValue::Chunk {
                    offset: 0,
                    bytes: bytes.clone(),
                    eof: true,
                }),
            },
        )))
        .expect("race read");
    writer.flush().expect("flush race read");
    let race_close = next_blob_request(&mut reader);
    send_read_image_cancel(&mut writer, "cancel-race", 61);
    writer
        .flush()
        .expect("flush cancellation with Close outstanding");
    loop {
        let frame = reader
            .read_message()
            .expect("race cancellation terminal")
            .expect("frame");
        let HarnessInputMessage::Emit(emit) = frame else {
            continue;
        };
        match *emit.event {
            Event::ToolCancelledReported(cancelled)
                if cancelled.call_id.as_str() == "cancel-race" =>
            {
                let display = cancelled.display.expect("cancelled image display");
                assert_eq!(display.args, tau_proto::blob_uri(&key));
                assert_eq!(display.status, ToolUseStatus::Warning);
                assert_eq!(display.status_text, "cancelled");
                break;
            }
            Event::ToolResultReported(result) if result.call_id.as_str() == "cancel-race" => {
                panic!("cancellation with Close outstanding reported success");
            }
            Event::ToolErrorReported(error) if error.call_id.as_str() == "cancel-race" => {
                panic!("cancellation with Close outstanding reported error");
            }
            _ => {}
        }
    }
    writer
        .write_message(&HarnessOutputMessage::BlobResult(Box::new(
            tau_proto::BlobResult {
                request_id: race_close.request_id,
                result: Ok(tau_proto::BlobValue::Done),
            },
        )))
        .expect("stale race close");
    writer.flush().expect("flush stale race close");

    send_read_image_start(&mut writer, &key, "shutdown-open", 70);
    send_read_image_start(&mut writer, &key, "shutdown-cleanup", 71);
    send_read_image_start(&mut writer, &key, "disconnect-cleanup", 72);
    writer.flush().expect("flush shutdown start");
    let shutdown_open = next_blob_request(&mut reader);
    let shutdown_cleanup_open = next_blob_request(&mut reader);
    let _disconnect_cleanup_open = next_blob_request(&mut reader);
    let shutdown_descriptor =
        tau_proto::BlobDescriptor::new(key.clone(), bytes.len() as u64).expect("descriptor");
    writer
        .write_message(&HarnessOutputMessage::BlobResult(Box::new(
            tau_proto::BlobResult {
                request_id: shutdown_open.request_id,
                result: Ok(tau_proto::BlobValue::Opened {
                    read: tau_proto::BlobReadId::parse("shutdown-read").expect("read id"),
                    descriptor: shutdown_descriptor.clone(),
                }),
            },
        )))
        .expect("shutdown open");
    writer.flush().expect("flush shutdown open");
    let _shutdown_read = next_blob_request(&mut reader);
    send_read_image_cancel(&mut writer, "shutdown-cleanup", 73);
    send_read_image_cancel(&mut writer, "disconnect-cleanup", 74);
    writer
        .flush()
        .expect("flush shutdown cleanup cancellations");
    let mut shutdown_cancellations = 0;
    while shutdown_cancellations < 2 {
        let frame = reader
            .read_message()
            .expect("shutdown cancellation output")
            .expect("frame");
        if matches!(
            frame,
            HarnessInputMessage::Emit(emit)
                if matches!(*emit.event, Event::ToolCancelledReported(_))
        ) {
            shutdown_cancellations += 1;
        }
    }
    writer
        .write_message(&HarnessOutputMessage::Deliver(
            tau_proto::EventDelivery::live(
                UnixMicros::new(75),
                Event::SessionShutdown(tau_proto::SessionShutdown {
                    session_id: session_id.clone(),
                }),
            ),
        ))
        .expect("session shutdown");
    writer.flush().expect("flush shutdown");
    let shutdown_close = next_blob_request(&mut reader);
    assert_eq!(shutdown_close.expected_session_id, session_id);
    let tau_proto::BlobOp::Close { read } = shutdown_close.op else {
        panic!("session shutdown must close the active read");
    };
    assert_eq!(read.as_str(), "shutdown-read");
    writer
        .write_message(&HarnessOutputMessage::BlobResult(Box::new(
            tau_proto::BlobResult {
                request_id: shutdown_cleanup_open.request_id,
                result: Ok(tau_proto::BlobValue::Opened {
                    read: tau_proto::BlobReadId::parse("shutdown-cleanup-read").expect("read id"),
                    descriptor: shutdown_descriptor,
                }),
            },
        )))
        .expect("late Open after session shutdown");
    writer.flush().expect("flush late shutdown Open");
    let late_shutdown_close = loop {
        match reader
            .read_message()
            .expect("late shutdown cleanup output")
            .expect("frame")
        {
            HarnessInputMessage::BlobRequest(request) => break request,
            HarnessInputMessage::Emit(emit)
                if matches!(
                    emit.event.as_ref(),
                    Event::ToolResultReported(result)
                        if result.call_id.as_str() == "shutdown-cleanup"
                ) || matches!(
                    emit.event.as_ref(),
                    Event::ToolErrorReported(error)
                        if error.call_id.as_str() == "shutdown-cleanup"
                ) || matches!(
                    emit.event.as_ref(),
                    Event::ToolCancelledReported(cancelled)
                        if cancelled.call_id.as_str() == "shutdown-cleanup"
                ) =>
            {
                panic!("late shutdown cleanup must not publish another terminal");
            }
            _ => {}
        }
    };
    assert_eq!(late_shutdown_close.expected_session_id, session_id);
    let tau_proto::BlobOp::Close { read } = late_shutdown_close.op else {
        panic!("late shutdown cleanup must issue Close");
    };
    assert_eq!(read.as_str(), "shutdown-cleanup-read");

    writer
        .write_message(&HarnessOutputMessage::Disconnect(
            tau_proto::Disconnect::default(),
        ))
        .expect("disconnect");
    writer.flush().expect("flush disconnect");
    done.join()
        .expect("extension thread")
        .expect("extension completes");
}

#[cfg(unix)]
fn send_read_image_start<W: Write>(
    writer: &mut HarnessOutputWriter<W>,
    key: &tau_proto::BlobKey,
    call_id: &str,
    timestamp: u64,
) {
    writer
        .write_message(&HarnessOutputMessage::Deliver(
            tau_proto::EventDelivery::live(
                UnixMicros::new(timestamp),
                Event::ToolStarted(ToolStarted {
                    model_visible_name: None,
                    parent_call_id: None,
                    invocation_policy: Default::default(),
                    call_id: ToolCallId::new(call_id),
                    tool_name: tau_proto::ToolName::new("work_read_image"),
                    arguments: cbor_map(vec![("key", CborValue::Text(key.to_string()))]),
                    agent_id: AgentId::parse("agent-image").expect("agent"),
                    originator: tau_proto::PromptOriginator::User,
                }),
            ),
        ))
        .expect("tool start");
}

#[cfg(unix)]
fn send_read_image_cancel<W: Write>(
    writer: &mut HarnessOutputWriter<W>,
    call_id: &str,
    timestamp: u64,
) {
    writer
        .write_message(&HarnessOutputMessage::Deliver(
            tau_proto::EventDelivery::live(
                UnixMicros::new(timestamp),
                Event::ToolCancelRequest(tau_proto::ToolCancelRequest {
                    target_call_id: ToolCallId::new(call_id),
                }),
            ),
        ))
        .expect("tool cancellation");
}

#[cfg(unix)]
fn next_blob_request<R: Read>(reader: &mut HarnessInputReader<R>) -> tau_proto::BlobRequest {
    loop {
        let frame = reader.read_message().expect("blob request").expect("frame");
        if let HarnessInputMessage::BlobRequest(request) = frame {
            return request;
        }
    }
}

/// A live, prefixed papercut call after `session.started` reaches the shared
/// per-instance User-storage path, while an unprefixed lookalike remains
/// unhandled by the dynamically scoped runtime dispatch.
#[test]
fn papercut_runtime_dispatches_only_prefixed_live_calls() {
    let session = Event::SessionStarted(tau_proto::SessionStarted {
        session_id: tau_proto::SessionId::parse("session-42").expect("session id"),
        reason: tau_proto::SessionStartReason::Initial,
    });
    let private_report = "private report: café\n\u{1b}";
    let mut prefixed = papercut_started("prefixed", "agent-one", private_report);
    prefixed.tool_name = tau_proto::ToolName::new("work_papercut");
    let frames = run_frames(
        true,
        [
            HarnessOutputMessage::Deliver(tau_proto::EventDelivery::live(
                UnixMicros::new(1),
                session,
            )),
            HarnessOutputMessage::Deliver(tau_proto::EventDelivery::live(
                UnixMicros::new(2),
                Event::ToolStarted(papercut_started(
                    "unprefixed",
                    "agent-one",
                    "must not dispatch",
                )),
            )),
            HarnessOutputMessage::Deliver(tau_proto::EventDelivery::live(
                UnixMicros::new(3),
                Event::ToolStarted(prefixed),
            )),
        ],
    );

    let appends: Vec<_> = frames
        .iter()
        .filter_map(|frame| match frame {
            HarnessInputMessage::ExtensionDataRequest(request)
                if matches!(request.op, ExtensionDataRequestOp::AppendFile { .. }) =>
            {
                Some(request)
            }
            _ => None,
        })
        .collect();
    let results: Vec<_> = frames
        .iter()
        .filter_map(|frame| match frame {
            HarnessInputMessage::Emit(emit) => match emit.event.as_ref() {
                Event::ToolResultReported(result) => Some(result),
                _ => None,
            },
            _ => None,
        })
        .collect();

    assert_eq!(appends.len(), 1);
    assert_eq!(appends[0].scope, ExtensionDataScope::User);
    let [result] = results.as_slice() else {
        panic!("expected only the prefixed result");
    };
    assert_eq!(result.call_id.as_str(), "prefixed");
    assert_papercut_display(
        result,
        ToolUseStatus::Warning,
        "not recorded",
        Some(private_report.len()),
    );
}

/// Live schedule and cancel mutations must publish complete transient timer
/// indicator replacements instead of keeping the timer tool call active.
#[test]
fn timer_runtime_declares_and_retracts_scheduled_indicator() {
    let mut schedule = started(
        "schedule",
        "agent-one",
        cbor_map(vec![
            ("action", CborValue::Text("schedule".to_owned())),
            ("timer_id", CborValue::Text("wake".to_owned())),
            ("delay_seconds", CborValue::Integer(60.into())),
            ("message", CborValue::Text("wake up".to_owned())),
        ]),
    );
    schedule.tool_name = tau_proto::ToolName::new("work_timer");
    let mut cancel = started(
        "cancel",
        "agent-one",
        cbor_map(vec![
            ("action", CborValue::Text("cancel".to_owned())),
            ("timer_id", CborValue::Text("wake".to_owned())),
        ]),
    );
    cancel.tool_name = tau_proto::ToolName::new("work_timer");
    let frames = run_frames(
        false,
        [
            HarnessOutputMessage::Deliver(tau_proto::EventDelivery::live(
                UnixMicros::new(1),
                Event::SessionStarted(tau_proto::SessionStarted {
                    session_id: tau_proto::SessionId::parse("session-42").expect("session id"),
                    reason: tau_proto::SessionStartReason::Initial,
                }),
            )),
            HarnessOutputMessage::Deliver(tau_proto::EventDelivery::live(
                UnixMicros::new(2),
                Event::ToolStarted(schedule),
            )),
            HarnessOutputMessage::Deliver(tau_proto::EventDelivery::live(
                UnixMicros::new(3),
                Event::ToolStarted(cancel),
            )),
        ],
    );

    let declarations = frames
        .iter()
        .filter_map(|frame| match frame {
            HarnessInputMessage::Emit(emit) => match emit.event.as_ref() {
                Event::AgentRuntimeIndicatorsDeclared(declaration) => {
                    assert!(!emit.persist);
                    Some(declaration.indicators.clone())
                }
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        declarations,
        [
            vec![tau_proto::AgentRuntimeIndicator::TimerScheduled],
            vec![]
        ]
    );
}

/// Successful replay reconstruction must publish timer presence after the
/// agent boundary rather than while historical facts are still arriving.
#[test]
fn timer_runtime_replay_declares_reconstructed_presence() {
    let agent = AgentId::parse("agent-one").expect("agent id");
    let mut start = started(
        "replay-schedule",
        agent.as_ref(),
        cbor_map(vec![
            ("action", CborValue::Text("schedule".to_owned())),
            ("timer_id", CborValue::Text("wake".to_owned())),
            ("delay_seconds", CborValue::Integer(60.into())),
            ("message", CborValue::Text("wake up".to_owned())),
        ]),
    );
    start.tool_name = tau_proto::ToolName::new("work_timer");
    let result = ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: start.call_id.clone(),
        tool_name: start.tool_name.clone(),
        tool_type: ToolType::Function,
        result: CborValue::Text("ok".to_owned()),
        provider_content: Vec::new(),
        kind: ToolResultKind::Final,
        display: None,
        originator: tau_proto::PromptOriginator::User,
    };
    let frames = run_frames(
        false,
        [
            HarnessOutputMessage::Deliver(tau_proto::EventDelivery::replay(
                UnixMicros::new(1),
                Event::ToolStarted(start),
            )),
            HarnessOutputMessage::Deliver(tau_proto::EventDelivery::replay(
                UnixMicros::new(2),
                Event::ToolResult(result),
            )),
            HarnessOutputMessage::Deliver(tau_proto::EventDelivery::live(
                UnixMicros::new(3),
                Event::AgentReplayComplete(AgentReplayComplete {
                    timer_presets_pending: false,
                    agent_id: agent,
                    session_id: None,
                    error: None,
                }),
            )),
        ],
    );

    assert!(frames.iter().any(|frame| matches!(
        frame,
        HarnessInputMessage::Emit(emit)
            if !emit.persist
                && matches!(
                    emit.event.as_ref(),
                    Event::AgentRuntimeIndicatorsDeclared(declaration)
                        if declaration.indicators
                            == [tau_proto::AgentRuntimeIndicator::TimerScheduled]
                )
    )));
}

/// Live session shutdown drops the current attribution before later calls, and
/// replayed papercut starts remain observation-only rather than issuing a
/// second session append.
#[test]
fn papercut_runtime_lifecycle_and_replay_do_not_append() {
    let session_id = tau_proto::SessionId::parse("session-42").expect("session id");
    let mut after_shutdown = papercut_started("after-shutdown", "agent-one", "late call");
    after_shutdown.tool_name = tau_proto::ToolName::new("work_papercut");
    let lifecycle_frames = run_frames(
        true,
        [
            HarnessOutputMessage::Deliver(tau_proto::EventDelivery::live(
                UnixMicros::new(1),
                Event::SessionStarted(tau_proto::SessionStarted {
                    session_id: session_id.clone(),
                    reason: tau_proto::SessionStartReason::Initial,
                }),
            )),
            HarnessOutputMessage::Deliver(tau_proto::EventDelivery::live(
                UnixMicros::new(2),
                Event::SessionShutdown(tau_proto::SessionShutdown { session_id }),
            )),
            HarnessOutputMessage::Deliver(tau_proto::EventDelivery::live(
                UnixMicros::new(3),
                Event::ToolStarted(after_shutdown),
            )),
        ],
    );
    let mut replayed = papercut_started("replayed", "agent-one", "already handled");
    replayed.tool_name = tau_proto::ToolName::new("work_papercut");
    let replay_frames = run_frames(
        true,
        [HarnessOutputMessage::Deliver(tau_proto::EventDelivery {
            prompt_trigger_fresh: None,
            publisher: None,
            event: Box::new(Event::ToolStarted(replayed)),
            replay: true,
            recorded_at: Some(UnixMicros::new(4)),
        })],
    );

    for frames in [&lifecycle_frames, &replay_frames] {
        assert!(frames.iter().all(|frame| !matches!(
            frame,
            HarnessInputMessage::ExtensionDataRequest(request)
                if matches!(request.op, ExtensionDataRequestOp::AppendFile { .. })
        )));
    }
    let result = lifecycle_frames
        .iter()
        .find_map(|frame| match frame {
            HarnessInputMessage::Emit(emit) => match emit.event.as_ref() {
                Event::ToolResultReported(result) => Some(result),
                _ => None,
            },
            _ => None,
        })
        .expect("live call after shutdown returns a best-effort receipt");
    assert_papercut_display(
        result,
        ToolUseStatus::Warning,
        "not recorded",
        Some("late call".len()),
    );
    assert!(!replay_frames.iter().any(|frame| matches!(frame,
        HarnessInputMessage::Emit(emit) if matches!(emit.event.as_ref(), Event::ToolResultReported(_))
    )));
}

/// Invalid configuration must fail closed instead of silently exposing the
/// opt-in diagnostic tool with a misspelled or unsupported setting.
#[test]
fn papercut_config_rejects_unknown_fields() {
    assert!(
        serde_json::from_value::<UtilsConfig>(serde_json::json!({
            "papercut": {"enabled": true}
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<UtilsConfig>(serde_json::json!({
            "papercut_history": {"enabled": true}
        }))
        .is_err()
    );
}

/// In-memory history fixture retains the same complete-byte generation check
/// as the harness, without touching any live reporter-owned state.
struct FakePapercutHistory {
    /// Shared active-file bytes, absent before reporting or after archive.
    active: Rc<RefCell<Option<Vec<u8>>>>,
    /// Count of RPC-equivalent operations issued by the extension.
    requests: Rc<RefCell<usize>>,
}

impl PapercutHistoryStorage for FakePapercutHistory {
    fn read(&self) -> Result<Option<Vec<u8>>, String> {
        *self.requests.borrow_mut() += 1;
        Ok(self.active.borrow().clone())
    }

    fn archive(&self, expected_generation: &str) -> Result<String, String> {
        *self.requests.borrow_mut() += 1;
        let mut active = self.active.borrow_mut();
        let contents = active.as_ref().ok_or("active file disappeared")?;
        if blake3::hash(contents).to_hex().as_str() != expected_generation {
            return Err("papercut records changed since they were validated".to_owned());
        }
        *active = None;
        Ok("papercuts.archive-0000000000000001.jsonl".to_owned())
    }
}

/// Build the sole archive argument without giving metadata reads any receipt.
fn archive_generation_arguments(generation: &str) -> CborValue {
    cbor_map(vec![(
        "expected_generation",
        CborValue::Text(generation.to_owned()),
    )])
}

/// Use the same rendered receipt as the Python caller and check it against
/// the structured snapshot retained for direct consumers.
fn archive_read_arguments(read: &CborValue) -> CborValue {
    let output = tau_proto::ToolOutput::from_cbor(read).expect("explicit list output");
    assert!(
        output.machine_data().is_none(),
        "independent data would mask the receipt"
    );
    let generation = output
        .headers()
        .into_iter()
        .find(|header| header.key == "generation")
        .expect("generation")
        .value;
    let text = rendered(read);
    let receipt = text
        .lines()
        .next()
        .expect("receipt")
        .strip_prefix("generation: ")
        .expect("generation");
    assert_eq!(receipt, generation);
    archive_generation_arguments(receipt)
}

/// Run a history operation through the production terminal builder.
fn history_tool_result(
    rt: &TimerRuntime,
    action: PapercutHistoryAction,
    arguments: CborValue,
) -> ToolResult {
    let mut invoke = started("call-history", "agent-one", arguments);
    invoke.tool_name = tau_proto::ToolName::new(match action {
        PapercutHistoryAction::List => PAPERCUT_LIST_TOOL_NAME,
        PapercutHistoryAction::Read => PAPERCUT_READ_TOOL_NAME,
        PapercutHistoryAction::Archive => PAPERCUT_ARCHIVE_TOOL_NAME,
    });
    let terminal = papercut_history_terminal(rt, &invoke, action);
    match terminal {
        tau_client::ToolTerminalOutcome::Result(result) => result,
        other => panic!("expected successful history terminal, got {other:?}"),
    }
}

/// A report appended after the listed snapshot must survive a stale archive;
/// a new list then permits archival of exactly the updated snapshot.
#[test]
fn papercut_history_archive_binds_returned_read() {
    let mut rt = runtime();
    rt.session_active = true;
    rt.papercut_history_supported = true;
    let line = b"{\"schema\":1,\"agent_id\":\"agent-one\",\"session_id\":\"session-one\",\"timestamp_us\":1000000,\"report\":\"report\"}\n";
    let active = Rc::new(RefCell::new(Some(line.to_vec())));
    let requests = Rc::new(RefCell::new(0));
    rt.papercut_history_storage = Some(Box::new(FakePapercutHistory {
        active: Rc::clone(&active),
        requests: Rc::clone(&requests),
    }));
    let read = rt
        .run_papercut_history(PapercutHistoryAction::List, &cbor_map(vec![]))
        .expect("list active papercut history");
    let args = archive_read_arguments(&read.output);
    active
        .borrow_mut()
        .as_mut()
        .expect("active papercut history exists before concurrent append")
        .extend_from_slice(line);
    assert!(
        rt.run_papercut_history(PapercutHistoryAction::Archive, &args)
            .expect_err("archive rejects stale generation")
            .contains("changed since")
    );
    assert_eq!(
        *requests.borrow(),
        2,
        "stale input must not issue archive RPC"
    );
    assert_eq!(
        active
            .borrow()
            .as_ref()
            .expect("stale archive preserves active history"),
        &line.repeat(2)
    );
    let read = rt
        .run_papercut_history(PapercutHistoryAction::List, &cbor_map(vec![]))
        .expect("list updated papercut history");
    rt.run_papercut_history(
        PapercutHistoryAction::Archive,
        &archive_read_arguments(&read.output),
    )
    .expect("archive matching papercut history generation");
    assert!(active.borrow().is_none());
}

/// The caller's generation must also reach the harness CAS unchanged when a
/// writer races between the extension's validation read and its archive RPC.
#[test]
fn papercut_history_archive_preserves_cas_after_validation() {
    /// Inject one append immediately before the fixture's conditional archive.
    struct RacingHistory {
        /// Ordinary snapshot and compare-and-swap behavior.
        inner: FakePapercutHistory,
        /// Complete report appended at the mutation boundary.
        appended: Vec<u8>,
    }
    impl PapercutHistoryStorage for RacingHistory {
        fn read(&self) -> Result<Option<Vec<u8>>, String> {
            self.inner.read()
        }
        fn archive(&self, expected_generation: &str) -> Result<String, String> {
            self.inner
                .active
                .borrow_mut()
                .as_mut()
                .expect("active history exists at injected archive race")
                .extend_from_slice(&self.appended);
            self.inner.archive(expected_generation)
        }
    }
    let mut rt = runtime();
    rt.session_active = true;
    rt.papercut_history_supported = true;
    let line = b"{\"schema\":1,\"agent_id\":\"agent-one\",\"session_id\":\"session-one\",\"timestamp_us\":1000000,\"report\":\"report\"}\n";
    let active = Rc::new(RefCell::new(Some(line.to_vec())));
    rt.papercut_history_storage = Some(Box::new(RacingHistory {
        inner: FakePapercutHistory {
            active: Rc::clone(&active),
            requests: Rc::new(RefCell::new(0)),
        },
        appended: line.to_vec(),
    }));
    let read = rt
        .run_papercut_history(PapercutHistoryAction::List, &cbor_map(vec![]))
        .expect("list papercut history before archive race");
    assert!(
        rt.run_papercut_history(
            PapercutHistoryAction::Archive,
            &archive_read_arguments(&read.output)
        )
        .expect_err("archive CAS rejects concurrent append")
        .contains("changed since")
    );
    assert_eq!(
        active
            .borrow()
            .as_ref()
            .expect("failed CAS preserves appended history"),
        &line.repeat(2)
    );
}

/// Missing, malformed, duplicate and extra archive arguments fail before any
/// storage access, and readers cannot accept archive arguments.
#[test]
fn papercut_history_rejects_invalid_archive_arguments() {
    let mut rt = runtime();
    rt.session_active = true;
    rt.papercut_history_supported = true;
    let requests = Rc::new(RefCell::new(0));
    rt.papercut_history_storage = Some(Box::new(FakePapercutHistory {
        active: Rc::new(RefCell::new(None)),
        requests: Rc::clone(&requests),
    }));
    let generation = blake3::hash(b"").to_hex().to_string();
    for args in [
        CborValue::Null,
        cbor_map(vec![]),
        archive_generation_arguments(""),
        archive_generation_arguments(&"a".repeat(63)),
        archive_generation_arguments(&"a".repeat(65)),
        archive_generation_arguments(&"G".repeat(64)),
        cbor_map(vec![("expected_generation", CborValue::Integer(1.into()))]),
        cbor_map(vec![("generation", CborValue::Text(generation.clone()))]),
        cbor_map(vec![
            ("expected_generation", CborValue::Text(generation.clone())),
            ("extra", CborValue::Null),
        ]),
        cbor_map(vec![
            ("expected_generation", CborValue::Text(generation.clone())),
            ("expected_generation", CborValue::Text(generation.clone())),
        ]),
    ] {
        assert!(
            rt.run_papercut_history(PapercutHistoryAction::Archive, &args)
                .is_err()
        );
    }
    for action in [PapercutHistoryAction::List, PapercutHistoryAction::Read] {
        assert!(
            rt.run_papercut_history(action, &archive_generation_arguments(&generation))
                .is_err()
        );
    }
    assert_eq!(*requests.borrow(), 0);
}

/// Absent and existing empty histories both return complete empty receipts;
/// absence stays a no-op, while an existing empty file retains normal archival.
#[test]
fn papercut_history_empty_read_and_archive() {
    for contents in [None, Some(Vec::new())] {
        let existed = contents.is_some();
        let mut rt = runtime();
        rt.session_active = true;
        rt.papercut_history_supported = true;
        let requests = Rc::new(RefCell::new(0));
        rt.papercut_history_storage = Some(Box::new(FakePapercutHistory {
            active: Rc::new(RefCell::new(contents)),
            requests: Rc::clone(&requests),
        }));
        let read = history_tool_result(&rt, PapercutHistoryAction::List, cbor_map(vec![]));
        assert_eq!(
            rendered(&read.result),
            format!(
                "generation: {}\ncount: 0\nformat: index: timestamp agent [session]",
                blake3::hash(b"").to_hex()
            )
        );
        let stats = read.display.expect("empty list display").stats;
        assert_eq!(
            (stats.matches, stats.lines, stats.bytes),
            (Some(0), Some(0), Some(0))
        );
        let result = rt
            .run_papercut_history(
                PapercutHistoryAction::Archive,
                &archive_read_arguments(&read.result),
            )
            .expect("archive empty papercut history");
        assert_eq!(
            rendered(&result.output),
            if existed {
                "archived: 0\narchive: papercuts.archive-0000000000000001.jsonl"
            } else {
                "archived: 0\narchive: none"
            }
        );
        assert_eq!(*requests.borrow(), if existed { 3 } else { 2 });
    }
}

/// List omits report bodies; read includes them, and archive preserves the
/// validated whole snapshot while removing it from active history.
#[test]
fn papercut_history_tools_separate_metadata_full_read_and_archive() {
    let mut rt = runtime();
    rt.session_active = true;
    rt.papercut_history_supported = true;
    let active = Rc::new(RefCell::new(Some(
        b"{\"schema\":1,\"agent_id\":\"agent-one\",\"session_id\":\"session-one\",\"timestamp_us\":1000000,\"report\":\"secret report\\ncaf\\u00e9\"}\n".to_vec(),
    )));
    rt.papercut_history_storage = Some(Box::new(FakePapercutHistory {
        active: Rc::clone(&active),
        requests: Rc::new(RefCell::new(0)),
    }));
    let list = history_tool_result(&rt, PapercutHistoryAction::List, cbor_map(vec![]));
    let list_body = "1: 1970-01-01T00:00:01Z agent-one [session-one]\n";
    assert_eq!(
        rendered(&list.result),
        format!(
            "generation: {}\ncount: 1\nformat: index: timestamp agent [session]\n\n{list_body}",
            blake3::hash(
                active
                    .borrow()
                    .as_ref()
                    .expect("listed papercut history remains active")
            )
            .to_hex()
        )
    );
    let display = list.display.expect("list display");
    assert!(display.args.is_empty() && display.payload.is_none());
    let stats = display.stats;
    assert_eq!(
        (stats.matches, stats.lines, stats.bytes),
        (Some(1), Some(1), Some(list_body.len() as u64))
    );
    let CborValue::Map(mut arguments) = archive_read_arguments(&list.result) else {
        panic!("arguments");
    };
    arguments.push((
        CborValue::Text("index".into()),
        CborValue::Integer(1.into()),
    ));
    let read = history_tool_result(&rt, PapercutHistoryAction::Read, CborValue::Map(arguments));
    let expected = "# Papercuts\n\n## 1970-01-01T00:00:01Z\n\n- Agent: `agent-one`\n- Session: `session-one`\n\n```text\nsecret report\ncafé\n```\n\n";
    assert_eq!(read.result, text_result(expected.to_owned()));
    let display = read.display.expect("read display");
    assert_eq!(display.args, "#1");
    assert!(display.payload.is_none());
    let stats = display.stats;
    assert_eq!(
        (stats.matches, stats.lines, stats.bytes),
        (Some(1), Some(12), Some(expected.len() as u64))
    );
    let archive = history_tool_result(
        &rt,
        PapercutHistoryAction::Archive,
        archive_read_arguments(&list.result),
    );
    assert_eq!(
        rendered(&archive.result),
        "archived: 1\narchive: papercuts.archive-0000000000000001.jsonl"
    );
    let display = archive.display.expect("archive display");
    assert!(display.args.is_empty() && display.payload.is_none());
    assert_eq!(display.stats.matches, Some(1));
    assert!(active.borrow().is_none());
    assert!(
        rendered(
            &rt.run_papercut_history(PapercutHistoryAction::List, &cbor_map(vec![]))
                .expect("empty list")
                .output
        )
        .contains("\ncount: 0\n")
    );
}

/// Invalid or unsupported records must block archive before any mutating RPC;
/// the exact private active bytes remain untouched.
#[test]
fn papercut_history_archive_fails_closed_on_malformed_snapshot() {
    let mut rt = runtime();
    rt.session_active = true;
    rt.papercut_history_supported = true;
    let active = Rc::new(RefCell::new(Some(b"invalid JSON\n".to_vec())));
    rt.papercut_history_storage = Some(Box::new(FakePapercutHistory {
        active: Rc::clone(&active),
        requests: Rc::new(RefCell::new(0)),
    }));
    assert_eq!(
        rt.run_papercut_history(
            PapercutHistoryAction::Archive,
            &archive_generation_arguments(
                blake3::hash(
                    active
                        .borrow()
                        .as_ref()
                        .expect("malformed history fixture exists")
                )
                .to_hex()
                .as_str()
            )
        )
        .expect_err("malformed record"),
        "invalid papercut record at line 1"
    );
    assert_eq!(
        active.borrow().as_deref(),
        Some(b"invalid JSON\n".as_slice())
    );
    *active.borrow_mut() = Some(
        b"{\"schema\":2,\"agent_id\":\"agent-one\",\"session_id\":\"session-one\",\"timestamp_us\":1000000,\"report\":\"report\"}\n".to_vec(),
    );
    assert_eq!(
        rt.run_papercut_history(
            PapercutHistoryAction::Archive,
            &archive_generation_arguments(
                blake3::hash(
                    active
                        .borrow()
                        .as_ref()
                        .expect("unsupported schema fixture exists")
                )
                .to_hex()
                .as_str()
            )
        )
        .expect_err("unsupported schema"),
        "unsupported papercut record schema at line 1"
    );
}

/// Unknown and older harness revisions produce a local unsupported error
/// before any history RPC is issued; current and compatible future minor
/// revisions remain available.
#[test]
fn papercut_history_on_old_harness_fails_before_storage_rpc() {
    for version in [
        None,
        Some(tau_proto::ProtocolVersion::new(10, 0)),
        Some(tau_proto::ProtocolVersion::new(9, 99)),
        Some(tau_proto::ProtocolVersion::new(10, 4)),
        Some(tau_proto::ProtocolVersion::new(
            tau_proto::PROTOCOL_VERSION.major - 1,
            99,
        )),
        Some(tau_proto::ProtocolVersion::new(
            tau_proto::PROTOCOL_VERSION.major + 1,
            0,
        )),
    ] {
        assert!(!supports_papercut_history(version));
        let mut rt = runtime();
        rt.session_active = true;
        rt.papercut_history_supported = supports_papercut_history(version);
        let requests = Rc::new(RefCell::new(0));
        rt.papercut_history_storage = Some(Box::new(FakePapercutHistory {
            active: Rc::new(RefCell::new(Some(b"original bytes".to_vec()))),
            requests: Rc::clone(&requests),
        }));
        for action in [
            PapercutHistoryAction::List,
            PapercutHistoryAction::Read,
            PapercutHistoryAction::Archive,
        ] {
            assert_eq!(
                rt.run_papercut_history(
                    action,
                    &if action == PapercutHistoryAction::List {
                        cbor_map(vec![])
                    } else {
                        let CborValue::Map(mut arguments) =
                            archive_generation_arguments(blake3::hash(b"").to_hex().as_str())
                        else {
                            panic!("arguments")
                        };
                        if action == PapercutHistoryAction::Read {
                            arguments.push((
                                CborValue::Text("index".into()),
                                CborValue::Integer(1.into()),
                            ));
                        }
                        CborValue::Map(arguments)
                    }
                )
                .expect_err("old harness"),
                "papercut history tools require harness protocol 10.1 or newer"
            );
        }
        assert_eq!(*requests.borrow(), 0);
    }
    assert!(supports_papercut_history(Some(tau_proto::PROTOCOL_VERSION)));
    assert!(supports_papercut_history(Some(
        tau_proto::ProtocolVersion::new(
            tau_proto::PROTOCOL_VERSION.major,
            tau_proto::PROTOCOL_VERSION.minor + 1,
        )
    )));
}

/// Reading one indexed report must not expose neighbors, and a stale snapshot
/// must fail rather than selecting a different report after concurrent changes.
#[test]
fn papercut_read_selects_one_report_and_rejects_stale_or_invalid_indices() {
    let mut rt = runtime();
    rt.session_active = true;
    rt.papercut_history_supported = true;
    let mut contents = Vec::new();
    for report in ["first body", "second body", "third body"] {
        let record = PapercutRecord::new(
            AgentId::parse("agent-one").expect("valid papercut test fixture"),
            tau_proto::SessionId::parse("session-one").expect("valid papercut test fixture"),
            UnixMicros::new(1_000_000),
            report.to_owned(),
        );
        contents.extend(serde_json::to_vec(&record).expect("valid papercut test fixture"));
        contents.push(b'\n');
    }
    let active = Rc::new(RefCell::new(Some(contents)));
    rt.papercut_history_storage = Some(Box::new(FakePapercutHistory {
        active: Rc::clone(&active),
        requests: Rc::new(RefCell::new(0)),
    }));
    let listed = rt
        .run_papercut_history(PapercutHistoryAction::List, &cbor_map(vec![]))
        .expect("valid papercut test fixture");
    assert!(!rendered(&listed.output).contains("body"));
    let CborValue::Map(mut args) = archive_read_arguments(&listed.output) else {
        panic!("arguments")
    };
    args.push((
        CborValue::Text("index".into()),
        CborValue::Integer(2.into()),
    ));
    let read = rt
        .run_papercut_history(PapercutHistoryAction::Read, &CborValue::Map(args.clone()))
        .expect("valid papercut test fixture");
    assert!(rendered(&read.output).contains("second body"));
    assert!(!rendered(&read.output).contains("first body"));
    assert!(!rendered(&read.output).contains("third body"));
    for index in [0, -1, 4] {
        args[1].1 = CborValue::Integer(index.into());
        assert!(
            rt.run_papercut_history(PapercutHistoryAction::Read, &CborValue::Map(args.clone()))
                .is_err()
        );
    }
    args[1].1 = CborValue::Integer(2.into());
    active
        .borrow_mut()
        .as_mut()
        .expect("valid papercut test fixture")
        .push(b'\n');
    assert!(
        rt.run_papercut_history(PapercutHistoryAction::Read, &CborValue::Map(args))
            .expect_err("read rejects stale generation")
            .contains("changed since")
    );
}

/// Ensures the model-visible schema retains its bounded report contract while
/// parsing accepts both exact limits and rejects blank or one-over reports.
#[test]
fn papercut_schema_and_validation_bound_report() {
    let schema = papercut_tool_spec()
        .parameters
        .expect("papercut parameter schema");
    assert_eq!(
        schema
            .pointer("/required/0")
            .and_then(serde_json::Value::as_str),
        Some("report")
    );
    assert_eq!(
        schema
            .pointer("/properties/report/maxLength")
            .and_then(serde_json::Value::as_u64),
        Some(MAX_PAPERCUT_REPORT_CHARS as u64)
    );

    let parse = |report: String| {
        parse_papercut_report(&cbor_map(vec![("report", CborValue::Text(report))]))
    };
    let report_at_scalar_limit = "x".repeat(MAX_PAPERCUT_REPORT_CHARS);
    let report_at_byte_limit = "\u{10ffff}".repeat(MAX_PAPERCUT_REPORT_CHARS);
    assert_eq!(report_at_byte_limit.len(), MAX_PAPERCUT_REPORT_BYTES);
    assert!(parse(report_at_scalar_limit).is_ok());
    assert!(parse(report_at_byte_limit.clone()).is_ok());

    assert_eq!(
        parse(" \n".to_owned()).expect_err("blank report"),
        "report must not be empty"
    );
    assert_eq!(
        parse("x".repeat(MAX_PAPERCUT_REPORT_CHARS + 1)).expect_err("one scalar over"),
        format!(
            "report must contain at most {MAX_PAPERCUT_REPORT_CHARS} Unicode scalars and {MAX_PAPERCUT_REPORT_BYTES} bytes"
        )
    );
    assert_eq!(
        parse(format!("{report_at_byte_limit}x")).expect_err("one byte over"),
        format!(
            "report must contain at most {MAX_PAPERCUT_REPORT_CHARS} Unicode scalars and {MAX_PAPERCUT_REPORT_BYTES} bytes"
        )
    );
}

/// One accepted papercut writes exactly one newline-terminated compact JSON
/// record whose attribution comes only from harness-owned tool and session
/// facts, not from model arguments.
#[test]
fn papercut_append_uses_harness_attribution_and_jsonl_newline() {
    let mut rt = runtime();
    rt.bound_session_id = Some(tau_proto::SessionId::parse("session-42").expect("session id"));
    rt.session_active = true;
    let storage = FakePapercutStorage::default();
    let lines = Rc::clone(&storage.lines);
    rt.papercut_storage = Some(Box::new(storage));
    let invoke = papercut_started("call-1", "agent-one", "tool output was confusing");

    let terminal = papercut_terminal(&rt, &invoke, UnixMicros::new(1_234));
    assert_eq!(rendered(&terminal.result), "");
    assert_papercut_display(
        &terminal,
        ToolUseStatus::Success,
        "ok",
        Some("tool output was confusing".len()),
    );
    let lines = lines.borrow();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].ends_with(b"\n"));
    assert_eq!(
        lines[0],
        b"{\"schema\":1,\"agent_id\":\"agent-one\",\"session_id\":\"session-42\",\"timestamp_us\":1234,\"report\":\"tool output was confusing\"}\n"
    );
}

/// A call without the current harness session remains a best-effort no-op and
/// must not reach storage with model-supplied or stale attribution.
#[test]
fn papercut_without_active_session_does_not_append() {
    let mut rt = runtime();
    let storage = FakePapercutStorage::default();
    let lines = Rc::clone(&storage.lines);
    rt.papercut_storage = Some(Box::new(storage));

    assert_eq!(
        rendered(
            &papercut_terminal(
                &rt,
                &papercut_started("call-1", "agent-one", "missing lifecycle state"),
                UnixMicros::new(1),
            )
            .result
        ),
        "status: not recorded\nreason: no active session is available"
    );
    assert!(lines.borrow().is_empty());
}

/// A failed append, including memory-only, quota, or RPC rejection, returns a
/// non-distraction outcome and never creates a retry loop.
#[test]
fn papercut_append_failure_does_not_distract_the_primary_task() {
    let mut rt = runtime();
    rt.bound_session_id = Some(tau_proto::SessionId::parse("session-42").expect("session id"));
    rt.session_active = true;
    let storage = FakePapercutStorage {
        fail: true,
        ..Default::default()
    };
    let lines = Rc::clone(&storage.lines);
    rt.papercut_storage = Some(Box::new(storage));

    let report = "memory-only storage denied";
    let outcome = papercut_terminal(
        &rt,
        &papercut_started("call-1", "agent-one", report),
        UnixMicros::new(1),
    );

    assert_eq!(
        rendered(&outcome.result),
        "status: not recorded\nreason: papercut storage rejected the report"
    );
    assert_papercut_display(
        &outcome,
        ToolUseStatus::Warning,
        "not recorded",
        Some(report.len()),
    );
    assert!(lines.borrow().is_empty());
}

/// Replay folds timer history only. Replayed papercut calls must not append a
/// second external record after the original live best-effort append.
#[test]
fn replayed_papercut_does_not_duplicate_append() {
    let mut rt = runtime();
    rt.bound_session_id = Some(tau_proto::SessionId::parse("session-42").expect("session id"));
    rt.session_active = true;
    let storage = FakePapercutStorage::default();
    let lines = Rc::clone(&storage.lines);
    rt.papercut_storage = Some(Box::new(storage));
    let invoke = papercut_started("call-1", "agent-one", "one-time report");

    assert!(rendered(&papercut_terminal(&rt, &invoke, UnixMicros::new(1)).result).is_empty());
    rt.handle_started_replay(&invoke, None);

    assert_eq!(lines.borrow().len(), 1);
    assert!(rt.pending_invocations.is_empty());
}

/// Confirm a live papercut terminal shares only the accepted report's byte
/// count.
fn assert_papercut_display(
    result: &ToolResult,
    status: ToolUseStatus,
    label: &str,
    report_bytes: Option<usize>,
) {
    let display = result.display.as_ref().expect("papercut display");
    assert_eq!(display.status, status);
    assert_eq!(display.status_text, label);
    assert_eq!(display.stats.bytes, report_bytes.map(|bytes| bytes as u64));
    assert!(display.args.is_empty() && display.payload.is_none() && display.info_chips.is_empty());
}
