use std::collections::VecDeque;
use std::io::{BufReader, Cursor, Read, Write};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};
use std::{
    collections as path_std_collections, io as path_std_io, net as path_std_net,
    path as path_std_path, sync as path_std_sync, thread,
};

use tau_proto::{
    HarnessInputMessage, HarnessInputReader, HarnessOutputMessage, HarnessOutputWriter,
    NativeReasoningEffort, ProviderBackendKind, Verbosity,
};

use super::*;

mod cache_refresh_admission_tests;
mod compaction_transport_retry_tests;
mod failure_accounting_tests;
#[path = "openai_tests/finite_attempt_tests.rs"]
pub(crate) mod finite_attempt;
mod finite_families_tests;
mod finite_login_tests;
mod image_resolution_tests;
mod responses_retry_hint_tests;
mod worker_reconciliation_tests;

/// Shared byte sink used by tests that run tau-client's writer thread.
#[derive(Clone, Default)]
pub(crate) struct SharedWriter {
    /// Shared byte buffer and notification for runtime output observers.
    bytes: Arc<(Mutex<Vec<u8>>, Condvar)>,
}

impl SharedWriter {
    /// Returns a snapshot of bytes written so far.
    fn bytes(&self) -> Vec<u8> {
        self.bytes.0.lock().expect("lock shared writer").clone()
    }

    /// Waits until the runtime appends bytes or the supplied deadline expires.
    fn wait_for_change(&self, previous_len: usize, deadline: Instant) {
        let (lock, cv) = &*self.bytes;
        let bytes = lock.lock().expect("lock shared writer");
        if bytes.len() != previous_len {
            return;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return;
        };
        let _ = cv
            .wait_timeout_while(bytes, remaining, |bytes| bytes.len() == previous_len)
            .expect("wait for shared writer");
    }
}

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let (lock, cv) = &*self.bytes;
        lock.lock().expect("lock shared writer").extend(buf);
        cv.notify_all();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Default)]
struct TestReportWaker {
    /// Number of reports made visible before the wake.
    wakes: Arc<AtomicUsize>,
}

impl WorkerReportWaker for TestReportWaker {
    fn wake_provider_loop(&self) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
    }
}

/// Blocking byte source used by tests that need to delay harness EOF.
#[derive(Clone, Default)]
pub(crate) struct BlockingInput {
    /// Shared input bytes, EOF flag, and reader-waiting observation.
    state: Arc<(Mutex<BlockingInputState>, Condvar)>,
}

/// Mutable state protected by [`BlockingInput`].
#[derive(Default)]
struct BlockingInputState {
    /// Bytes still available to the runtime reader.
    bytes: VecDeque<u8>,
    /// True once reads should return EOF after buffered bytes are consumed.
    closed: bool,
    /// True after the runtime reader blocks waiting for more bytes.
    waiting_for_more: bool,
}

impl BlockingInput {
    /// Appends encoded harness bytes for the runtime reader.
    fn push(&self, bytes: impl IntoIterator<Item = u8>) {
        let (lock, cv) = &*self.state;
        let mut state = lock.lock().expect("blocking input lock");
        state.bytes.extend(bytes);
        state.waiting_for_more = false;
        cv.notify_all();
    }

    /// Makes the reader return EOF after currently buffered bytes are consumed.
    fn close(&self) {
        let (lock, cv) = &*self.state;
        lock.lock().expect("blocking input lock").closed = true;
        cv.notify_all();
    }

    /// Waits until the runtime reader is parked for more harness input.
    fn wait_for_reader_waiting(&self, timeout: Duration) {
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + timeout;
        let mut state = lock.lock().expect("blocking input lock");
        while !state.waiting_for_more {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                panic!("runtime reader did not block for more input before timeout");
            };
            let (next, wait) = cv
                .wait_timeout(state, remaining)
                .expect("wait for input read");
            state = next;
            if wait.timed_out() && !state.waiting_for_more {
                panic!("runtime reader did not block for more input before timeout");
            }
        }
    }
}

impl Read for BlockingInput {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let (lock, cv) = &*self.state;
        let mut state = lock.lock().expect("blocking input lock");
        loop {
            if !state.bytes.is_empty() {
                let mut read = 0;
                while read < buf.len() {
                    let Some(byte) = state.bytes.pop_front() else {
                        break;
                    };
                    buf[read] = byte;
                    read += 1;
                }
                state.waiting_for_more = false;
                return Ok(read);
            }
            if state.closed {
                return Ok(0);
            }
            state.waiting_for_more = true;
            cv.notify_all();
            state = cv.wait(state).expect("wait for blocking input");
        }
    }
}

fn chatgpt_auth() -> OpenAiAuth {
    OpenAiAuth {
        access_token: "access".to_owned(),
        refresh_token: "refresh".to_owned(),
        expires_at_ms: u64::MAX,
        account_id: Some("account".to_owned()),
    }
}

fn model_ids(models: &[ProviderModelInfo]) -> Vec<String> {
    models.iter().map(|model| model.id.to_string()).collect()
}

fn decode_frames(bytes: &[u8]) -> Vec<HarnessInputMessage> {
    let mut reader = HarnessInputReader::new(BufReader::new(bytes));
    let mut frames = Vec::new();
    while let Some(frame) = reader.read_message().expect("decode frame") {
        frames.push(frame);
    }
    frames
}

/// Decodes a concurrent writer snapshot, returning `None` when it ends midway
/// through a frame and the caller should retry after the next synchronization.
fn try_decode_frames(bytes: &[u8]) -> Option<Vec<HarnessInputMessage>> {
    let mut reader = HarnessInputReader::new(BufReader::new(bytes));
    let mut frames = Vec::new();
    loop {
        match reader.read_message() {
            Ok(Some(frame)) => frames.push(frame),
            Ok(None) => return Some(frames),
            Err(tau_proto::DecodeError::Io(error))
                if error.kind() == path_std_io::ErrorKind::UnexpectedEof =>
            {
                return None;
            }
            Err(error) => panic!("decode concurrent runtime frame: {error}"),
        }
    }
}

/// Concurrent polling may observe every proper prefix of a valid frame, but it
/// must accept only the complete frame and must still reject malformed complete
/// bytes rather than classifying them as a transient writer cut.
#[test]
fn concurrent_frame_polling_distinguishes_mid_frame_from_malformed_output() {
    const ITERATIONS: usize = 256;
    let message = HarnessInputMessage::emit_transient(Event::ProviderResponseFinishedReported(
        simple_finished(
            tau_proto::AgentPromptId::parse("ap-mid-frame").expect("prompt id"),
            tau_proto::AgentId::parse("agent-mid-frame").expect("agent id"),
            tau_proto::PromptOriginator::User,
            "complete",
        ),
    ));
    let mut encoded = Vec::new();
    tau_proto::PeerOutputWriter::new(&mut encoded)
        .write_message(&message)
        .expect("encode polling fixture");
    let (snapshot_tx, snapshot_rx) = mpsc::sync_channel::<Vec<u8>>(1);
    let publisher = thread::spawn({
        let encoded = encoded.clone();
        move || {
            for _ in 0..ITERATIONS {
                for cut in 1..=encoded.len() {
                    snapshot_tx
                        .send(encoded[..cut].to_vec())
                        .expect("publish controlled writer snapshot");
                }
            }
        }
    });

    for _ in 0..ITERATIONS {
        for cut in 1..=encoded.len() {
            let snapshot = snapshot_rx.recv().expect("receive writer snapshot");
            if cut < encoded.len() {
                assert!(
                    try_decode_frames(&snapshot).is_none(),
                    "proper frame prefix {cut} must remain transient"
                );
            } else {
                assert_eq!(
                    try_decode_frames(&snapshot),
                    Some(vec![message.clone()]),
                    "complete frame must become authoritative"
                );
            }
        }
    }
    publisher.join().expect("snapshot publisher");

    let malformed = [0xff, 0xff];
    assert!(
        std::panic::catch_unwind(|| try_decode_frames(&malformed)).is_err(),
        "complete malformed output must remain a strict decode failure"
    );
}

fn encode_frames(frames: &[HarnessOutputMessage]) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut writer = HarnessOutputWriter::new(&mut bytes);
        if !matches!(frames.first(), Some(HarnessOutputMessage::Configure(_))) {
            writer
                .write_message(&HarnessOutputMessage::Configure(tau_proto::Configure {
                    purpose: tau_proto::ConfigurePurpose::Runtime,
                    artifact_limits: Default::default(),
                    harness_protocol_version: None,
                    tool_prefix: None,
                    config: tau_proto::CborValue::Map(Vec::new()),
                    instance_name: tau_proto::ExtensionName::parse("test-extension")
                        .expect("test extension name must satisfy the identifier grammar"),
                    state_dir: None,
                    secrets: path_std_collections::BTreeMap::new(),
                    absent_optional_secrets: Default::default(),
                    settings_files: Default::default(),
                }))
                .expect("encode initial configure");
        }
        for frame in frames {
            writer.write_message(frame).expect("encode frame");
        }
        writer.flush().expect("flush frames");
    }
    bytes
}

/// Waits for a complete runtime output snapshot satisfying `predicate`.
///
/// Runtime tests use this only to observe a protocol boundary; worker and
/// scheduler ordering itself is controlled by channels and input frame order.
fn wait_for_runtime_frames(
    output: &SharedWriter,
    predicate: impl Fn(&[HarnessInputMessage]) -> bool,
) -> Vec<HarnessInputMessage> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let bytes = output.bytes();
        if let Some(frames) = try_decode_frames(&bytes)
            && predicate(&frames)
        {
            return frames;
        }
        assert!(
            Instant::now() < deadline,
            "runtime output boundary not reached"
        );
        output.wait_for_change(bytes.len(), deadline);
    }
}

fn live_event(recorded_at: u64, event: Event) -> HarnessOutputMessage {
    HarnessOutputMessage::deliver_live(tau_proto::UnixMicros::new(recorded_at), event)
}

fn replay_event(recorded_at: u64, event: Event) -> HarnessOutputMessage {
    HarnessOutputMessage::deliver_replay(tau_proto::UnixMicros::new(recorded_at), event)
}

fn input_event(message: &HarnessInputMessage) -> Option<&Event> {
    match message {
        HarnessInputMessage::Emit(emit) => Some(emit.event.as_ref()),
        _ => None,
    }
}

fn session_dir(status: tau_proto::SessionDirStatus) -> tau_proto::HarnessSessionDir {
    tau_proto::HarnessSessionDir {
        session_id: "session-1"
            .parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        path: path_std_path::PathBuf::from("/tmp/tau-test-session-1"),
        status,
    }
}

fn model_id(provider: &str, model: &str) -> ModelId {
    ModelId::new(ProviderName::new(provider), ModelName::new(model))
}

pub(super) fn prompt() -> tau_proto::AgentPromptCreated {
    tau_proto::AgentPromptCreated {
        reusable_system_prompt_bytes: None,
        agent_prompt_id: "sp-1"
            .parse::<tau_proto::AgentPromptId>()
            .expect("known-safe AgentPromptId must be valid"),
        agent_id: tau_proto::AgentId::parse("agent-1").expect("agent id"),
        session_id: "session-1"
            .parse::<tau_proto::SessionId>()
            .expect("known-safe SessionId must be valid"),
        system_prompt: String::new(),
        context: tau_proto::PromptContext {
            blocks: vec![tau_proto::ContextBlock::UserInput(
                tau_proto::UserInputBlock {
                    items: vec![ContextItem::Message(tau_proto::MessageItem {
                        role: tau_proto::ContextRole::User,
                        content: vec![tau_proto::ContentPart::Text {
                            text: "hello".to_owned(),
                        }],
                        phase: None,
                        responses_raw_json: None,
                    })],
                },
            )],
        },
        tools: Vec::new(),
        tools_ref: None,
        local_summary_continuation: Vec::new(),
        summary_time: None,
        hosted_tools: Vec::new(),
        model: model_id(CHATGPT_PROVIDER_NAME, "gpt-5.6-sol"),
        model_params: Default::default(),
        tool_choice: tau_proto::ToolChoice::Auto,
        originator: tau_proto::PromptOriginator::User,
        ctx_id: None,
        compaction: None,
        operation: tau_proto::PromptOperation::Inference,
    }
}

/// Builds the cache-only prefix corresponding to [`prompt`].
fn prewarm() -> tau_proto::AgentPromptPrewarmRequested {
    let prompt = prompt();
    tau_proto::AgentPromptPrewarmRequested {
        agent_id: prompt.agent_id,
        session_id: prompt.session_id,
        system_prompt: prompt.system_prompt,
        context: prompt.context,
        tools: prompt.tools,
        hosted_tools: prompt.hosted_tools,
        model: Some(prompt.model),
        model_params: prompt.model_params,
        tool_choice: prompt.tool_choice,
        originator: prompt.originator,
    }
}

/// Both directed maintenance operations must pass hosted definitions to the
/// Codex lowering boundary without dropping their access, size, or filters.
#[test]
fn prewarm_and_refresh_preserve_hosted_tools_for_lowering() {
    let mut request = prewarm();
    request.hosted_tools = vec![tau_proto::HostedToolDefinition::WebSearch {
        access: tau_proto::ProviderWebSearchAccess::Cached,
        context_size: Some(tau_proto::WebSearchContextSize::High),
        allowed_domains: vec!["example.org".to_owned(), "example.net".to_owned()],
    }];
    let mut refresh = cache_refresh("pcr-00000000000000000000000000000001");
    refresh.prompt = request.clone();
    for prefix in [&request, &refresh.prompt] {
        let lowered = prewarm_prompt(prefix, false);
        assert_eq!(lowered.hosted_tools, request.hosted_tools);
        assert_eq!(lowered.tools, request.tools);
        assert_eq!(lowered.system_prompt, request.system_prompt);
        assert_eq!(lowered.context, &request.context);
        assert!(!lowered.debug_provider_requests);
    }
    assert!(prewarm_prompt(&prewarm(), false).hosted_tools.is_empty());
}

/// Builds one bounded cache refresh around the standard prewarm request.
fn cache_refresh(id: &str) -> tau_proto::AgentCacheRefreshRequested {
    tau_proto::AgentCacheRefreshRequested {
        refresh_id: tau_proto::ProviderCacheRefreshId::parse(id).expect("refresh id"),
        prompt: prewarm(),
        stop_after_millis: NonZeroU32::new(1_000).expect("nonzero"),
    }
}

/// A silent prewarm and a duplicate request must remain off the provider loop;
/// dispatching the real prompt cancels the warm work and completes normally.
#[test]
fn silent_duplicate_prewarm_does_not_block_real_prompt() {
    let input = BlockingInput::default();
    input.push(encode_frames(&[
        live_event(11, Event::AgentPromptPrewarmRequested(prewarm())),
        live_event(12, Event::AgentPromptPrewarmRequested(prewarm())),
    ]));
    let (started_tx, started_rx) = mpsc::channel();
    let executions = Arc::new(AtomicUsize::new(0));
    let executor_count = Arc::clone(&executions);
    let prewarm_executor: PrewarmExecutor = Arc::new(move |mut execution| {
        executor_count.fetch_add(1, Ordering::SeqCst);
        let (wake_tx, wake_rx) = mpsc::channel();
        let _guard = execution.abort.register_waker(Arc::new(move || {
            let _ = wake_tx.send(());
        }));
        started_tx.send(()).expect("announce prewarm start");
        wake_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("real prompt cancels silent prewarm");
        assert!(
            execution.abort.is_aborted(),
            "wake must represent owned cancellation"
        );
        tau_proto::ProviderCacheRefreshStatus::Cancelled
    });
    let prompt_executor: PromptExecutor = Arc::new(|execution| {
        let mut writer = execution.frame_writer();
        writer
            .send_report(HarnessInputMessage::emit_transient(
                Event::ProviderResponseFinishedReported(simple_finished(
                    execution.job.agent_prompt_id,
                    execution.job.prompt.agent_id,
                    execution.job.prompt.originator,
                    "done",
                )),
            ))
            .expect("finished");
    });
    let profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let prompt_profiles = profiles.clone();
    let output = SharedWriter::default();
    let runtime_output = output.clone();
    let runtime_input = input.clone();
    let runtime = thread::spawn(move || {
        run_inner_with_executors(
            runtime_input,
            runtime_output,
            profiles,
            move |_| prompt_profiles.clone(),
            1,
            prompt_executor,
            prewarm_executor,
        )
        .expect("run provider");
    });
    started_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("prewarm worker starts");
    finite_attempt::execute_first_on(&input, &output, prompt());
    wait_for_runtime_frames(&output, |frames| {
        frames.iter().any(|frame| {
            matches!(
                input_event(frame),
                Some(Event::ProviderResponseFinishedReported(finished))
                    if finished.agent_prompt_id.as_str() == "sp-1"
            )
        })
    });
    input.close();
    runtime.join().expect("provider exits");
    assert_eq!(
        executions.load(Ordering::SeqCst),
        1,
        "duplicate prewarm must not start a second worker"
    );
}

/// A lifecycle-aware refresh produces exactly one content-free terminal report.
#[test]
fn cache_refresh_reports_correlated_terminal() {
    let refresh_id = tau_proto::ProviderCacheRefreshId::parse("pcr-test").expect("refresh id");
    let input = BlockingInput::default();
    input.push(encode_frames(&[live_event(
        11,
        Event::AgentCacheRefreshRequested(tau_proto::AgentCacheRefreshRequested {
            refresh_id: refresh_id.clone(),
            prompt: prewarm(),
            stop_after_millis: NonZeroU32::new(1_000).expect("nonzero"),
        }),
    )]));
    let prewarm_executor: PrewarmExecutor =
        Arc::new(|_| tau_proto::ProviderCacheRefreshStatus::Succeeded);
    let profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let prompt_profiles = profiles.clone();
    let prompt_executor: PromptExecutor = Arc::new(|execution| {
        let mut writer = execution.frame_writer();
        writer
            .send_report(HarnessInputMessage::emit_transient(
                Event::ProviderResponseFinishedReported(simple_finished(
                    execution.job.agent_prompt_id,
                    execution.job.prompt.agent_id,
                    execution.job.prompt.originator,
                    "done",
                )),
            ))
            .expect("finished");
    });
    let output = SharedWriter::default();
    let runtime_output = output.clone();
    let runtime_input = input.clone();
    let runtime = thread::spawn(move || {
        run_inner_with_executors(
            runtime_input,
            runtime_output,
            profiles,
            move |_| prompt_profiles.clone(),
            1,
            prompt_executor,
            prewarm_executor,
        )
        .expect("run provider");
    });
    wait_for_runtime_frames(&output, |frames| {
        frames.iter().any(|frame| {
            matches!(
                input_event(frame),
                Some(Event::ProviderCacheRefreshFinishedReported(finished))
                    if finished.refresh_id == refresh_id
                        && finished.status
                            == tau_proto::ProviderCacheRefreshStatus::Succeeded
            )
        })
    });
    input.close();
    runtime.join().expect("provider exits");
}

/// Directed cancellation is consumed before the following real prompt on the
/// Provider FIFO and never delays that prompt.
#[test]
fn cache_refresh_cancel_precedes_real_prompt() {
    let refresh_id =
        tau_proto::ProviderCacheRefreshId::parse("pcr-cancel-order").expect("refresh id");
    let input = BlockingInput::default();
    input.push(encode_frames(&[live_event(
        11,
        Event::AgentCacheRefreshRequested(tau_proto::AgentCacheRefreshRequested {
            refresh_id: refresh_id.clone(),
            prompt: prewarm(),
            stop_after_millis: NonZeroU32::new(1_000).expect("nonzero"),
        }),
    )]));
    let (started_tx, started_rx) = mpsc::channel();
    let prewarm_executor: PrewarmExecutor = Arc::new(move |mut execution| {
        let (wake_tx, wake_rx) = mpsc::channel();
        let _guard = execution.abort.register_waker(Arc::new(move || {
            let _ = wake_tx.send(());
        }));
        started_tx.send(()).expect("started");
        wake_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("directed cancel wakes refresh");
        tau_proto::ProviderCacheRefreshStatus::Cancelled
    });
    let profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let prompt_profiles = profiles.clone();
    let prompt_executor: PromptExecutor = Arc::new(|execution| {
        let mut writer = execution.frame_writer();
        writer
            .send_report(HarnessInputMessage::emit_transient(
                Event::ProviderResponseFinishedReported(simple_finished(
                    execution.job.agent_prompt_id,
                    execution.job.prompt.agent_id,
                    execution.job.prompt.originator,
                    "done",
                )),
            ))
            .expect("finished");
    });
    let output = SharedWriter::default();
    let runtime_output = output.clone();
    let runtime_input = input.clone();
    let runtime = thread::spawn(move || {
        run_inner_with_executors(
            runtime_input,
            runtime_output,
            profiles,
            move |_| prompt_profiles.clone(),
            1,
            prompt_executor,
            prewarm_executor,
        )
        .expect("run provider");
    });
    started_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("refresh starts");
    input.push(encode_frames(&[live_event(
        12,
        Event::AgentCacheRefreshCancelRequested(tau_proto::AgentCacheRefreshCancelRequested {
            refresh_id: refresh_id.clone(),
            reason: tau_proto::ProviderCacheRefreshCancelReason::RealPrompt,
        }),
    )]));
    finite_attempt::execute_first_on(&input, &output, prompt());
    wait_for_runtime_frames(&output, |frames| {
        let cancelled = frames.iter().any(|frame| {
            matches!(
                input_event(frame),
                Some(Event::ProviderCacheRefreshFinishedReported(finished))
                    if finished.refresh_id == refresh_id
                        && finished.status == tau_proto::ProviderCacheRefreshStatus::Cancelled
            )
        });
        let prompt_finished = frames.iter().any(|frame| {
            matches!(
                input_event(frame),
                Some(Event::ProviderResponseFinishedReported(finished))
                    if finished.agent_prompt_id.as_str() == "sp-1"
            )
        });
        cancelled && prompt_finished
    });
    input.close();
    runtime.join().expect("provider exits");
}

/// Session shutdown must wake silent prewarm transport work and retain worker
/// ownership until its exact completion reaches the provider loop.
#[test]
fn session_shutdown_cancels_and_joins_silent_prewarm() {
    let input = BlockingInput::default();
    input.push(encode_frames(&[live_event(
        11,
        Event::AgentPromptPrewarmRequested(prewarm()),
    )]));
    let (started_tx, started_rx) = mpsc::channel();
    let (canceled_tx, canceled_rx) = mpsc::channel();
    let prewarm_executor: PrewarmExecutor = Arc::new(move |mut execution| {
        let (wake_tx, wake_rx) = mpsc::channel();
        let _guard = execution.abort.register_waker(Arc::new(move || {
            let _ = wake_tx.send(());
        }));
        started_tx.send(()).expect("announce prewarm start");
        wake_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("shutdown cancels silent prewarm");
        assert!(execution.abort.is_aborted());
        canceled_tx.send(()).expect("announce cancellation");
        tau_proto::ProviderCacheRefreshStatus::Cancelled
    });
    let profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let prompt_profiles = profiles.clone();
    let output = SharedWriter::default();
    let runtime_input = input.clone();
    let runtime = thread::spawn(move || {
        run_inner_with_executors(
            runtime_input,
            output,
            profiles,
            move |_| prompt_profiles.clone(),
            1,
            production_prompt_executor(),
            prewarm_executor,
        )
        .expect("run provider");
    });
    started_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("prewarm worker starts");
    input.push(encode_frames(&[live_event(
        12,
        Event::SessionShutdown(tau_proto::SessionShutdown {
            session_id: "session-1"
                .parse::<tau_proto::SessionId>()
                .expect("known-safe SessionId must be valid"),
        }),
    )]));
    canceled_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("shutdown reaches prewarm");
    input.close();
    runtime.join().expect("provider joins canceled prewarm");
}

/// Mutable credential rotation observed by unrelated prompt resolution must
/// cancel old-profile prewarm work rather than waiting for another prewarm.
#[test]
fn profile_rotation_cancels_active_prewarm() {
    let input = BlockingInput::default();
    input.push(encode_frames(&[live_event(
        11,
        Event::AgentPromptPrewarmRequested(prewarm()),
    )]));
    let (started_tx, started_rx) = mpsc::channel();
    let (canceled_tx, canceled_rx) = mpsc::channel();
    let prewarm_executor: PrewarmExecutor = Arc::new(move |mut execution| {
        let (wake_tx, wake_rx) = mpsc::channel();
        let _guard = execution.abort.register_waker(Arc::new(move || {
            let _ = wake_tx.send(());
        }));
        started_tx.send(()).expect("announce prewarm start");
        wake_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("profile rotation cancels prewarm");
        assert!(execution.abort.is_aborted());
        canceled_tx.send(()).expect("announce cancellation");
        tau_proto::ProviderCacheRefreshStatus::Cancelled
    });
    let prompt_executor: PromptExecutor = Arc::new(|execution| {
        let mut writer = execution.frame_writer();
        writer
            .send_report(HarnessInputMessage::emit_transient(
                Event::ProviderResponseFinishedReported(simple_finished(
                    execution.job.agent_prompt_id,
                    execution.job.prompt.agent_id,
                    execution.job.prompt.originator,
                    "done",
                )),
            ))
            .expect("finished");
    });
    let profiles = Arc::new(Mutex::new(profiles_with_chatgpt_auth(chatgpt_auth())));
    let startup_profiles = profiles.lock().expect("profiles").clone();
    let load_profiles = Arc::clone(&profiles);
    let output = SharedWriter::default();
    let runtime_output = output.clone();
    let runtime_input = input.clone();
    let runtime = thread::spawn(move || {
        run_inner_with_executors(
            runtime_input,
            runtime_output,
            startup_profiles,
            move |_| load_profiles.lock().expect("profiles").clone(),
            1,
            prompt_executor,
            prewarm_executor,
        )
        .expect("run provider");
    });
    started_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("prewarm worker starts");
    {
        let mut profiles = profiles.lock().expect("profiles");
        let BuiltinProviderProfile::Chatgpt(profile) = profiles
            .providers
            .get_mut(&ProviderName::new("chatgpt"))
            .expect("chatgpt profile")
        else {
            panic!("expected ChatGPT profile");
        };
        profile.auth.access_token = "rotated-access".to_owned();
    }
    let mut rotated_prompt = prompt();
    rotated_prompt.agent_id = tau_proto::AgentId::parse("agent-2").expect("agent id");
    finite_attempt::execute_first_on(&input, &output, rotated_prompt);
    canceled_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("profile reconciliation reaches active prewarm");
    input.close();
    runtime.join().expect("provider exits");
}

/// Minimal configured Chat Completions model for runtime routing fixtures.
fn chat_model(id: &str) -> ChatCompletionsModel {
    ChatCompletionsModel {
        id: ModelName::new(id),
        display_name: None,
        context_window: tau_proto::TokenCount::new(128_000),
        max_input_tokens: None,
        max_output_tokens: None,
        compat: None,
        tags: Vec::new(),
        hosted_tool_capabilities: Vec::new(),
        supported_tool_types: vec![tau_proto::ToolType::Function],
        input_modalities: Vec::new(),
        tool_result_modalities: Vec::new(),
        supports_parallel_tool_calls: true,
        local_summary_compaction: None,
        cache_contract: None,
        est_uncached_input_cost_1m_usd: Default::default(),
        est_cached_input_cost_1m_usd: Default::default(),
        est_cache_write_input_cost_1m_usd: Default::default(),
        est_output_cost_1m_usd: Default::default(),
        est_cache_storage_cost_1m_token_hour_usd: None,
    }
}

/// Ensures material Responses, Chat Completions, OpenRouter, unavailable, and
/// backend-family changes produce the intended inference identity boundaries.
#[test]
fn inference_profile_identity_tracks_chat_completions_rotation() {
    let provider = ChatCompletionsProvider {
        base_url: "https://generic.invalid/v1".to_owned(),
        api_key: "old-key".to_owned(),
        models: vec![chat_model("model")],
        ..ChatCompletionsProvider::default()
    };
    let old = PromptBackend::ChatCompletions {
        provider: Arc::new(provider.clone()),
        model_index: 0,
    };
    let mut rotated = provider;
    rotated.api_key = "new-key".to_owned();
    let new = PromptBackend::ChatCompletions {
        provider: Arc::new(rotated.clone()),
        model_index: 0,
    };
    let mut moved = rotated;
    moved.base_url = "https://replacement.invalid/v1".to_owned();
    let moved = PromptBackend::ChatCompletions {
        provider: Arc::new(moved),
        model_index: 0,
    };
    let mut profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let mut refresh_rejections = OAuthRefreshRejectionCache::default();
    let responses = resolve_prompt_backend(
        &prompt().model,
        &mut profiles,
        &mut refresh_rejections,
        &test_network_policy(),
        None,
    )
    .expect("configured Responses backend");

    assert_ne!(
        backend_profile_identity(&old),
        backend_profile_identity(&new)
    );
    assert_ne!(
        backend_profile_identity(&new),
        backend_profile_identity(&responses),
        "backend-kind replacement changes inference identity"
    );
    assert_ne!(
        backend_profile_identity(&old),
        backend_profile_identity(&moved),
        "generic Chat Completions base URL is material identity"
    );

    let router_old = crate::chat_completions::OpenRouterProfile {
        cache_diagnostics: Default::default(),
        api_key: "router-old".to_owned(),
        models: vec![chat_model("route/model")],
    };
    let router_new = crate::chat_completions::OpenRouterProfile {
        api_key: "router-new".to_owned(),
        ..router_old.clone()
    };
    let router_backend =
        |profile: &crate::chat_completions::OpenRouterProfile| PromptBackend::ChatCompletions {
            provider: Arc::new(profile.to_chat_completions()),
            model_index: 0,
        };
    assert_ne!(
        backend_profile_identity(&router_backend(&router_old)),
        backend_profile_identity(&router_backend(&router_new)),
        "OpenRouter route credential rotation changes identity"
    );

    let PromptBackend::Responses(responses_config) = responses else {
        panic!("resolved ChatGPT profile must use Responses");
    };
    for credentials in [
        tau_provider_codex::ResolvedCredentials::new(
            "rotated-token".to_owned(),
            Some("account".to_owned()),
        ),
        tau_provider_codex::ResolvedCredentials::new(
            "token".to_owned(),
            Some("replacement-account".to_owned()),
        ),
    ] {
        let rotated = tau_provider_codex::resolved_config_for_model(
            &tau_proto::ModelName::new(responses_config.model_id()),
            credentials,
            responses_config.mode(),
        );
        assert_ne!(
            responses_profile_identity(&responses_config),
            responses_profile_identity(&rotated),
            "Responses key and account are material profile identity"
        );
    }
    assert_eq!(
        backend_profile_identity(&PromptBackend::Unavailable {
            login_required: None,
        }),
        None,
        "removed profiles carry no stale identity"
    );
}

/// Exercises the exact worker-channel commit handoff: output is queued first,
/// targeted cancellation wins before main-loop drain, a peer still commits,
/// and the consumed marker permits later prompt-ID reuse.
#[test]
pub(crate) fn targeted_cancel_between_output_enqueue_and_main_drain_is_terminal_once() {
    let (tx, rx) = mpsc::channel();
    let target: tau_proto::AgentPromptId = "target"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    let peer: tau_proto::AgentPromptId = "peer"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    let agent_id = tau_proto::AgentId::parse("agent-1").expect("agent id");
    let originator = tau_proto::PromptOriginator::User;
    let oversized_target = HarnessInputMessage::emit_transient(
        Event::ProviderResponseUpdatedReported(ProviderResponseUpdated {
            agent_prompt_id: target.clone(),
            agent_id: agent_id.clone(),
            deltas: vec![tau_proto::ProviderResponseTextDelta::Message {
                output_index: 0,
                text: "must not commit".repeat(1024 * 1024),
                phase: None,
            }],
            compaction: None,
            status: None,
            response_stats: None,
            originator: originator.clone(),
        }),
    );
    assert!(
        tau_client::MAX_OUTBOUND_FRAME_BYTES
            < tau_client::encoded_outbound_frame_bytes(&oversized_target)
                .expect("measure oversized typed report"),
        "fixture must cross the final client admission boundary"
    );
    assert!(
        tau_client::encoded_outbound_frame_bytes(&oversized_target)
            .expect("remeasure oversized typed report")
            < tau_proto::MAX_SEMANTIC_MESSAGE_BYTES,
        "fixture must remain inside the old worker decoder boundary"
    );
    let target_waker = TestReportWaker::default();
    WorkerReportSink {
        tx: tx.clone(),
        waker: target_waker.clone(),
        worker_output_depth: WorkerQueueState::enabled(),
        cancel_generation: 0,
        agent_prompt_id: target.clone(),
        attempt: tau_proto::ProviderAttempt::ONE,
    }
    .send_report(oversized_target.clone())
    .expect("worker sink accepts an oversized report before cancellation arbitration");
    assert_eq!(target_waker.wakes.load(Ordering::SeqCst), 1);

    let mut beyond_decoder_limit = oversized_target;
    let HarnessInputMessage::Emit(emit) = &mut beyond_decoder_limit else {
        unreachable!("fixture is an emitted provider update");
    };
    let Event::ProviderResponseUpdatedReported(update) = emit.event.as_mut() else {
        unreachable!("fixture is a provider update");
    };
    let tau_proto::ProviderResponseTextDelta::Message { text, .. } = &mut update.deltas[0] else {
        unreachable!("fixture carries one message delta");
    };
    *text = "rejected before enqueue".repeat(1024 * 1024);
    assert!(
        tau_proto::MAX_SEMANTIC_MESSAGE_BYTES
            < tau_client::encoded_outbound_frame_bytes(&beyond_decoder_limit)
                .expect("measure decoder-limit fixture")
    );
    WorkerReportSink {
        tx: tx.clone(),
        waker: target_waker.clone(),
        worker_output_depth: WorkerQueueState::enabled(),
        cancel_generation: 0,
        agent_prompt_id: target.clone(),
        attempt: tau_proto::ProviderAttempt::ONE,
    }
    .send_report(beyond_decoder_limit)
    .expect("worker queues bounded progress for the same cancellation arbitration");
    assert_eq!(target_waker.wakes.load(Ordering::SeqCst), 2);
    tx.send(WorkerMessage::Output {
        output: prepare_worker_report(HarnessInputMessage::emit_transient(
            Event::ProviderResponseUpdatedReported(ProviderResponseUpdated {
                agent_prompt_id: target.clone(),
                agent_id: agent_id.clone(),
                deltas: Vec::new(),
                compaction: None,
                status: Some(tau_proto::ProviderResponseStatusUpdate {
                    text: "discarding tentative output".to_owned(),
                    clear_response: true,
                    retry: None,
                    native_tool: None,
                }),
                response_stats: None,
                originator: originator.clone(),
            }),
        ))
        .expect("prepare target clear"),
        output_cost: None,
        cancel_generation: 0,
        agent_prompt_id: target.clone(),
    })
    .expect("queue target clear");
    for (id, text) in [(&target, "stale success"), (&peer, "peer success")] {
        let mut finished = simple_finished(id.clone(), agent_id.clone(), originator.clone(), text);
        if id == &target {
            finished.backend = Some(ProviderBackend {
                kind: ProviderBackendKind::PublicResponses,
                base_url: "https://responses.example/v1".to_owned(),
                transport: ProviderBackendTransport::HttpSse,
                stale_chain_fallback: false,
            });
        }
        tx.send(WorkerMessage::Output {
            output: prepare_worker_report(HarnessInputMessage::emit_transient(
                Event::ProviderResponseFinishedReported(finished),
            ))
            .expect("prepare terminal"),
            output_cost: None,
            cancel_generation: 0,
            agent_prompt_id: id.clone(),
        })
        .expect("queue terminal");
    }

    let cancellation = CancellationState::default();
    cancellation.cancel(target.clone());
    let mut committed = Vec::new();
    while let Ok(WorkerMessage::Output {
        output,
        output_cost,
        cancel_generation,
        agent_prompt_id,
        ..
    }) = rx.try_recv()
    {
        if let Some(observation) = output_cost {
            observation.finish("dequeued");
        }
        if let Some(output) = validate_worker_output_for_commit(
            output,
            cancel_generation,
            0,
            false,
            &agent_prompt_id,
            &cancellation,
        )
        .expect("validate worker output")
        {
            committed.push(output);
        }
    }

    assert_eq!(
        committed
            .iter()
            .filter(|message| matches!(
                input_event(message.message()),
                Some(Event::ProviderResponseUpdatedReported(update))
                    if update.agent_prompt_id == target
                        && !update.status.as_ref().is_some_and(|status| status.clear_response)
            ))
            .count(),
        0,
        "queued tentative target delta must be discarded"
    );
    let clear_position = committed
        .iter()
        .position(|message| {
            matches!(
                input_event(message.message()),
                Some(Event::ProviderResponseUpdatedReported(update))
                    if update.agent_prompt_id == target
                        && update.status.as_ref().is_some_and(|status| status.clear_response)
            )
        })
        .expect("intentional target clear must commit");
    let canceled_position = committed
        .iter()
        .position(|message| {
            matches!(
                input_event(message.message()),
                Some(Event::ProviderResponseFinishedReported(finished))
                    if finished.agent_prompt_id == target
                        && finished.error.as_deref() == Some("(cancelled by harness)")
            )
        })
        .expect("canceled final must commit");
    assert!(clear_position < canceled_position);
    assert_eq!(
        committed
            .iter()
            .filter(|message| matches!(
                input_event(message.message()),
                Some(Event::ProviderResponseFinishedReported(finished))
                    if finished.agent_prompt_id == target
                        && finished.error.as_deref() == Some("(cancelled by harness)")
            ))
            .count(),
        1,
        "target lifecycle must close exactly once as canceled"
    );
    assert!(committed.iter().any(|message| matches!(
        input_event(message.message()),
        Some(Event::ProviderResponseFinishedReported(finished))
            if finished.agent_prompt_id == target
                && finished.error.as_deref() == Some("(cancelled by harness)")
                && finished.backend.as_ref().is_some_and(|backend| {
                    backend.kind == ProviderBackendKind::PublicResponses
                })
                && finished.provider_attempt == tau_proto::ProviderAttempt::ONE
    )));
    assert!(committed.iter().any(|message| matches!(
        input_event(message.message()),
        Some(Event::ProviderResponseFinishedReported(finished))
            if finished.agent_prompt_id == peer
                && finished.error.as_deref() == Some("peer success")
    )));
    assert!(
        !cancellation.is_canceled(&target),
        "targeted marker is consumed only by terminal commit"
    );

    let reused = validate_worker_output_for_commit(
        prepare_worker_report(HarnessInputMessage::emit_transient(
            Event::ProviderResponseFinishedReported(simple_finished(
                target.clone(),
                agent_id,
                originator,
                "reused prompt success",
            )),
        ))
        .expect("prepare reused output"),
        0,
        0,
        false,
        &target,
        &cancellation,
    )
    .expect("validate worker output")
    .expect("reused prompt ID may commit");
    assert!(matches!(
        input_event(reused.message()),
        Some(Event::ProviderResponseFinishedReported(finished))
            if finished.agent_prompt_id == target
                && finished.error.as_deref() == Some("reused prompt success")
    ));
}

/// Worker preparation preserves the semantic producer's inclusive 16-MiB
/// boundary before the main loop applies its stricter client admission.
#[test]
fn worker_report_preparation_preserves_decoder_limit_boundary() {
    let boundary = input_message_with_encoded_size(tau_proto::MAX_SEMANTIC_MESSAGE_BYTES);
    let prepared = prepare_worker_report(boundary).expect("accept exact semantic boundary");
    assert_eq!(
        prepared.encoded_bytes(),
        tau_proto::MAX_SEMANTIC_MESSAGE_BYTES
    );

    let oversized = input_message_with_encoded_size(tau_proto::MAX_SEMANTIC_MESSAGE_BYTES + 1);
    assert!(prepare_worker_report(oversized).is_err());
}

/// Both enforced budgets suppress only content, preserving billing and
/// attempt identity without inventing first-output timing.
#[test]
fn oversized_provider_output_discards_only_content_at_each_handoff() {
    let prompt: tau_proto::AgentPromptId = "oversize".parse().expect("prompt");
    let agent = tau_proto::AgentId::parse("agent").expect("agent");
    for budget in [
        tau_client::MAX_OUTBOUND_FRAME_BYTES,
        tau_proto::MAX_SEMANTIC_MESSAGE_BYTES,
    ] {
        let prepare = |event| {
            tau_client::PeerOutput::prepare(HarnessInputMessage::emit_transient(event))
                .expect("measure")
        };
        let content = "x".repeat(budget as usize);
        let update = prepare(Event::ProviderResponseUpdatedReported(
            ProviderResponseUpdated {
                agent_prompt_id: prompt.clone(),
                agent_id: agent.clone(),
                originator: Default::default(),
                deltas: vec![tau_proto::ProviderResponseTextDelta::Message {
                    output_index: 0,
                    text: content.clone(),
                    phase: None,
                }],
                response_stats: None,
                compaction: None,
                status: None,
            },
        ));
        assert!(update.encoded_bytes() > budget);
        let bounded =
            worker_report_sink::bound_provider_report(update, budget).expect("bounded progress");
        assert!(bounded.encoded_bytes() < 1024);
        let HarnessInputMessage::Emit(emit) = bounded.message() else {
            panic!("report")
        };
        assert!(
            matches!(emit.event.as_ref(), Event::ProviderResponseUpdatedReported(update) if update.deltas == [tau_proto::ProviderResponseTextDelta::Suppressed] && update.response_stats.is_none())
        );
        let mut terminal =
            simple_finished(prompt.clone(), agent.clone(), Default::default(), content);
        terminal.usage = Some(tau_proto::ProviderTokenUsage {
            response_received_tokens: 9,
            ..Default::default()
        });
        terminal.provider_attempt = tau_proto::ProviderAttempt::new(3).expect("nonzero attempt");
        let output = prepare(Event::ProviderResponseFinishedReported(terminal));
        let bounded =
            worker_report_sink::bound_provider_report(output, budget).expect("bounded terminal");
        assert!(bounded.encoded_bytes() < 1024);
        let HarnessInputMessage::Emit(emit) = bounded.message() else {
            panic!("report")
        };
        assert!(
            matches!(emit.event.as_ref(), Event::ProviderResponseFinishedReported(report) if report.failure_kind == Some(tau_proto::ProviderFailureKind::OutputTooLarge) && report.provider_attempt.get() == 3 && report.usage.as_ref().is_some_and(|usage| usage.response_received_tokens == 9) && report.output_items.is_empty())
        );
    }
}

/// Construct one simple input message with the exact current CBOR frame size.
fn input_message_with_encoded_size(target: u64) -> HarnessInputMessage {
    let mut low = 0_usize;
    let mut high = usize::try_from(target).expect("test target fits usize");
    loop {
        let middle = low + (high - low) / 2;
        let candidate = HarnessInputMessage::Disconnect(tau_proto::Disconnect {
            reason: Some("x".repeat(middle)),
        });
        let bytes = tau_client::encoded_outbound_frame_bytes(&candidate)
            .expect("measure sized worker fixture");
        if bytes == target {
            return candidate;
        }
        if bytes < target {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
}

/// The production main-loop drain must arbitrate cancellation before the
/// client's lower 8-MiB frame cap, so an already-canceled oversized tentative
/// update cannot stop the runtime before its small clear and canceled terminal.
#[test]
fn canceled_oversized_worker_report_reaches_real_client_boundary_as_small_terminal() {
    let input = BlockingInput::default();
    input.push(encode_frames(&[]));
    let executor: PromptExecutor = Arc::new(move |execution| {
        let agent_prompt_id = execution.job.agent_prompt_id.clone();
        let agent_id = execution.job.prompt.agent_id.clone();
        let originator = execution.job.prompt.originator.clone();
        execution.cancellation.cancel(agent_prompt_id.clone());
        let mut sink = execution.frame_writer();
        let oversized = HarnessInputMessage::emit_transient(
            Event::ProviderResponseUpdatedReported(ProviderResponseUpdated {
                agent_prompt_id: agent_prompt_id.clone(),
                agent_id: agent_id.clone(),
                deltas: vec![tau_proto::ProviderResponseTextDelta::Message {
                    output_index: 0,
                    text: "discard at main-loop cancellation".repeat(300 * 1024),
                    phase: None,
                }],
                compaction: None,
                status: None,
                response_stats: None,
                originator: originator.clone(),
            }),
        );
        let encoded_bytes =
            tau_client::encoded_outbound_frame_bytes(&oversized).expect("measure oversized update");
        assert!(tau_client::MAX_OUTBOUND_FRAME_BYTES < encoded_bytes);
        assert!(encoded_bytes < tau_proto::MAX_PROTOCOL_MESSAGE_BYTES);
        sink.send_report(oversized).expect("queue oversized update");
        sink.send_report(HarnessInputMessage::emit_transient(
            Event::ProviderResponseUpdatedReported(ProviderResponseUpdated {
                agent_prompt_id: agent_prompt_id.clone(),
                agent_id: agent_id.clone(),
                deltas: Vec::new(),
                compaction: None,
                status: Some(tau_proto::ProviderResponseStatusUpdate {
                    text: "discarding tentative output".to_owned(),
                    clear_response: true,
                    retry: None,
                    native_tool: None,
                }),
                response_stats: None,
                originator: originator.clone(),
            }),
        ))
        .expect("queue intentional clear");
        sink.send_report(HarnessInputMessage::emit_transient(
            Event::ProviderResponseFinishedReported(simple_finished(
                agent_prompt_id,
                agent_id,
                originator,
                "stale success",
            )),
        ))
        .expect("queue stale terminal");
    });
    let profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let prompt_profiles = profiles.clone();
    let output = SharedWriter::default();
    let runtime_output = output.clone();
    let runtime_input = input.clone();
    let runtime = thread::spawn(move || {
        run_inner_with_prompt_executor(
            runtime_input,
            runtime_output,
            profiles,
            move |_| prompt_profiles.clone(),
            1,
            executor,
        )
        .expect("oversized cancellation runtime");
    });
    finite_attempt::execute_first_on(&input, &output, prompt());
    let frames = wait_for_runtime_frames(&output, |frames| {
        frames.iter().any(|frame| {
            matches!(
                input_event(frame),
                Some(Event::ProviderResponseFinishedReported(finished))
                    if finished.agent_prompt_id.as_str() == "sp-1"
                        && finished.error.as_deref() == Some("(cancelled by harness)")
            )
        })
    });
    let provider_events = frames
        .iter()
        .filter_map(input_event)
        .filter(|event| {
            matches!(
                event,
                Event::ProviderResponseUpdatedReported(_)
                    | Event::ProviderResponseFinishedReported(_)
            )
        })
        .collect::<Vec<_>>();
    assert!(matches!(
        provider_events.as_slice(),
        [
            Event::ProviderResponseUpdatedReported(clear),
            Event::ProviderResponseFinishedReported(finished)
        ] if clear.status.as_ref().is_some_and(|status| status.clear_response)
            && finished.error.as_deref() == Some("(cancelled by harness)")
    ));

    input.push(encode_frames(&[HarnessOutputMessage::Disconnect(
        tau_proto::Disconnect {
            reason: Some("done".to_owned()),
        },
    )]));
    input.close();
    runtime
        .join()
        .expect("oversized cancellation runtime joins");
    decode_frames(&output.bytes());
}

/// Registered ChatGPT profiles must publish their models even when credentials
/// are absent, because authentication affects execution rather than discovery.
#[test]
fn chatgpt_profile_publishes_models_even_without_auth_tokens() {
    let models = models_for_auth(&OpenAiAuth::default());

    assert!(model_ids(&models).starts_with(&["chatgpt/gpt-6-sol".to_owned()]));
}

/// Ensures ChatGPT publication exposes the owned model set and mirrors the
/// backend capability split: GPT-5.6 and GPT-6 use standalone rather than
/// inline compaction in the default standard mode, while older models retain
/// inline compaction.
#[test]
fn chatgpt_oauth_publishes_chatgpt_models() {
    // ChatGPT/Codex is a provider namespace named `chatgpt`; there is no
    // compatibility fallback to an `openai-codex` provider name.
    let models = models_for_auth(&chatgpt_auth());

    assert_eq!(
        model_ids(&models),
        vec![
            "chatgpt/gpt-6-sol",
            "chatgpt/gpt-6.1-sol",
            "chatgpt/gpt-6.1-terra",
            "chatgpt/gpt-6-luna",
            "chatgpt/gpt-5.6-sol",
            "chatgpt/gpt-5.6-terra",
            "chatgpt/gpt-5.6-luna",
            "chatgpt/gpt-6-astra",
            "chatgpt/gpt-6.2-astra",
            "chatgpt/gpt-6.2-sol",
            "chatgpt/gpt-5.3-codex"
        ]
    );
    assert!(
        models
            .iter()
            .filter(|model| {
                model.id.model.as_str().starts_with("gpt-5.6-")
                    || model.id.model.as_str().starts_with("gpt-6-")
                    || model.id.model.as_str().starts_with("gpt-6.1-")
                    || model.id.model.as_str().starts_with("gpt-6.2-")
            })
            .all(|model| !model.supports_compaction)
    );
    assert!(
        models
            .iter()
            .filter(|model| {
                model.id.model.as_str().starts_with("gpt-5.6-")
                    || model.id.model.as_str().starts_with("gpt-6-")
                    || model.id.model.as_str().starts_with("gpt-6.1-")
                    || model.id.model.as_str().starts_with("gpt-6.2-")
            })
            .all(|model| model.supports_standalone_compaction)
    );
    assert!(
        models
            .iter()
            .filter(|model| {
                !model.id.model.as_str().starts_with("gpt-5.6-")
                    && !model.id.model.as_str().starts_with("gpt-6-")
                    && !model.id.model.as_str().starts_with("gpt-6.1-")
                    && !model.id.model.as_str().starts_with("gpt-6.2-")
            })
            .all(|model| model.supports_compaction)
    );
}

/// ChatGPT profiles resolve to the Codex Responses transport configuration.
#[test]
fn resolves_chatgpt_to_codex_responses_backend() {
    // ChatGPT is OAuth-backed and enables Codex-specific transport and replay
    // features owned by this provider slice.
    let mut profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let mut refresh_rejections = OAuthRefreshRejectionCache::default();

    let config = resolve_responses_backend(
        &model_id(CHATGPT_PROVIDER_NAME, "gpt-5.4"),
        &mut profiles,
        &mut refresh_rejections,
        &test_network_policy(),
        None,
    )
    .expect("chatgpt backend");

    assert_eq!(config.base_url(), tau_provider_codex::DEFAULT_BASE_URL);
    assert!(config.credentials_match("access", Some("account")));
    assert!(config.supports_compaction());
    assert!(config.supports_phase());
    assert!(config.supports_encrypted_reasoning());
}

/// Assistant phase metadata remains limited to the supported Codex model
/// families.
#[test]
fn chatgpt_phase_metadata_is_model_specific() {
    // The assistant `phase` field is only accepted by newer Codex model
    // families, so the hardcoded resolver must preserve the old whitelist.
    let mut profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let mut refresh_rejections = OAuthRefreshRejectionCache::default();

    let old = resolve_responses_backend(
        &model_id(CHATGPT_PROVIDER_NAME, "gpt-5.2-codex"),
        &mut profiles,
        &mut refresh_rejections,
        &test_network_policy(),
        None,
    )
    .expect("old codex backend");
    let new = resolve_responses_backend(
        &model_id(CHATGPT_PROVIDER_NAME, "gpt-5.3-codex"),
        &mut profiles,
        &mut refresh_rejections,
        &test_network_policy(),
        None,
    )
    .expect("new codex backend");

    assert!(!old.supports_phase());
    assert!(new.supports_phase());
}

/// Extra-high reasoning metadata remains limited to supported model families.
#[test]
fn xhigh_metadata_is_model_specific() {
    // The UI cycles through the provider-published effort list, so hardcoded
    // metadata must preserve xhigh only for model families that accept it.
    let models = models_for_auth(&chatgpt_auth());
    let ids_with_xhigh = models
        .iter()
        .filter(|model| model.efforts.contains(NativeReasoningEffort::XHigh))
        .map(|model| model.id.to_string())
        .collect::<Vec<_>>();

    assert_eq!(
        ids_with_xhigh,
        vec![
            "chatgpt/gpt-6-sol",
            "chatgpt/gpt-6.1-sol",
            "chatgpt/gpt-6.1-terra",
            "chatgpt/gpt-6-luna",
            "chatgpt/gpt-5.6-sol",
            "chatgpt/gpt-5.6-terra",
            "chatgpt/gpt-5.6-luna",
            "chatgpt/gpt-6-astra",
            "chatgpt/gpt-6.2-astra",
            "chatgpt/gpt-6.2-sol",
            "chatgpt/gpt-5.3-codex"
        ]
    );
}

/// ChatGPT model declarations must publish accepted verbosity choices so UI
/// cycling follows the provider snapshot.
#[test]
fn verbosity_metadata_is_published_for_chatgpt_models() {
    let models = models_for_auth(&chatgpt_auth());
    let gpt = models
        .iter()
        .find(|model| model.id.to_string() == "chatgpt/gpt-5.6-sol")
        .expect("gpt-5.6-sol model");

    assert_eq!(
        gpt.verbosities,
        vec![Verbosity::Low, Verbosity::Medium, Verbosity::High]
    );
}

/// Accepted provider prompts must enter worker execution concurrently rather
/// than waiting for an earlier prompt to finish.
#[test]
fn prompt_workers_start_concurrently() {
    let mut first = prompt();
    first.agent_prompt_id = "sp-par-1"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    let mut second = prompt();
    second.agent_prompt_id = "sp-par-2"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    let started = path_std_sync::Arc::new((Mutex::new((0_usize, 0_usize)), Condvar::new()));
    let executor_started = started.clone();
    let executor: PromptExecutor = path_std_sync::Arc::new(move |execution| {
        let agent_prompt_id = execution.job.agent_prompt_id.clone();
        let originator = execution.job.prompt.originator.clone();
        let (lock, cv) = &*executor_started;
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut guard = lock.lock().expect("started lock");
        guard.0 += 1;
        guard.1 = guard.1.max(guard.0);
        cv.notify_all();
        while guard.0 < 2 {
            let now = Instant::now();
            let Some(remaining) = deadline.checked_duration_since(now) else {
                break;
            };
            let (next, wait) = cv.wait_timeout(guard, remaining).expect("wait for peer");
            guard = next;
            if wait.timed_out() {
                break;
            }
        }
        drop(guard);

        let mut writer = execution.frame_writer();
        write_prompt_submitted(&agent_prompt_id, &originator, &mut writer).expect("submitted");
        writer
            .send_report(HarnessInputMessage::emit_transient(
                Event::ProviderResponseFinishedReported(simple_finished(
                    agent_prompt_id.clone(),
                    tau_proto::AgentId::parse("agent-1").expect("valid test agent id"),
                    originator,
                    "done",
                )),
            ))
            .expect("finished");

        let mut guard = lock.lock().expect("started lock");
        guard.0 -= 1;
        cv.notify_all();
    });

    let profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let mut runtime = finite_attempt::FiniteProvider::start(profiles, 2, executor);
    runtime.execute_first(first.clone());
    runtime.execute_first(second.clone());
    runtime.await_outcome(&first.agent_prompt_id);
    runtime.await_outcome(&second.agent_prompt_id);
    let frames = runtime.finish();

    let max_started = started.0.lock().expect("started lock").1;
    assert_eq!(max_started, 2, "both prompt workers should overlap");
    let finished_count = frames
        .iter()
        .filter(|frame| {
            matches!(
                input_event(frame),
                Some(Event::ProviderResponseFinishedReported(_))
            )
        })
        .count();
    assert_eq!(finished_count, 2);
}

/// Pre-egress Chat cancellation retains the scheduler ordinal while correctly
/// omitting backend metadata.
#[test]
fn pre_egress_chat_cancellation_retains_attempt_without_backend() {
    let prompt = prompt();
    let mut bytes = Vec::new();
    {
        let mut writer = PeerOutputWriter::new(&mut bytes);
        finish_canceled_attempt(
            &prompt.agent_prompt_id,
            &prompt,
            &mut writer,
            false,
            None,
            tau_proto::ProviderAttempt::new(3).expect("attempt"),
        )
        .expect("finish cancellation");
    }
    let frames = decode_frames(&bytes);
    assert!(matches!(
        input_event(&frames[0]),
        Some(Event::ProviderResponseFinishedReported(finished))
            if finished.provider_attempt.get() == 3 && finished.backend.is_none()
    ));
}

/// A later public Responses attempt canceled before dispatch retains backend
/// identity observed by an earlier finite attempt in the same logical turn.
#[test]
fn later_pre_egress_attempt_cancellation_retains_prior_backend() {
    let prompt = prompt();
    let prior_backend = ProviderBackend {
        kind: ProviderBackendKind::PublicResponses,
        base_url: "https://responses.example/v1".to_owned(),
        transport: ProviderBackendTransport::HttpSse,
        stale_chain_fallback: false,
    };
    let cancellation = Arc::new(CancellationState::default());
    cancellation.cancel(prompt.agent_prompt_id.clone());
    let mut retry_ctx = SharedRetryContext {
        cancellation,
        current_apid: prompt.agent_prompt_id.clone(),
        cancel_generation: 0,
    };
    let runtime = CodexRuntime::new(Arc::new(test_network_policy()));
    let provider = ResponsesProvider::default();
    let model: ResponsesModel =
        serde_json::from_value(serde_json::json!({"id": "test-model"})).expect("model");
    let mut bytes = Vec::new();
    {
        let mut writer = PeerOutputWriter::new(&mut bytes);
        handle_public_responses_backend(
            &prompt.agent_prompt_id,
            &prompt,
            &provider,
            &model,
            responses::Route::Generic,
            &mut writer,
            &mut retry_ctx,
            ChatGptPromptExecutionContext {
                image_resolution: None,
                debug_provider_requests: false,
                runtime: &runtime,
                prior_backend: Some(&prior_backend),
                logical_attempt: tau_provider_codex::LogicalAttempt::new(2),
                compact_route_unavailable: &|_| {},
            },
        )
        .expect("finish later pre-egress cancellation");
    }
    let frames = decode_frames(&bytes);
    assert!(matches!(
        input_event(&frames[0]),
        Some(Event::ProviderResponseFinishedReported(finished))
            if finished.backend.as_ref() == Some(&prior_backend)
                && finished.provider_attempt
                    == tau_proto::ProviderAttempt::new(2).expect("provider attempt")
                && finished.error.as_deref() == Some("(cancelled by harness)")
    ));
}

/// A typed context-window rejection bypasses the effectively unlimited logical
/// retry scheduler and emits one final response with no retry status.
#[test]
fn context_window_rejection_finishes_once_without_retry_status() {
    let input = BlockingInput::default();
    input.push(encode_frames(&[]));
    let attempts = Arc::new(AtomicUsize::new(0));
    let executor_attempts = Arc::clone(&attempts);
    let executor: PromptExecutor = Arc::new(move |execution| {
        executor_attempts.fetch_add(1, Ordering::SeqCst);
        let mut writer = execution.frame_writer();
        let mut finished = simple_finished(
            execution.job.agent_prompt_id,
            execution.job.prompt.agent_id,
            execution.job.prompt.originator,
            "context window exceeded",
        );
        finished.failure_kind = Some(tau_proto::ProviderFailureKind::ContextWindowExceeded);
        writer
            .send_report(HarnessInputMessage::emit_transient(
                Event::ProviderResponseFinishedReported(finished),
            ))
            .expect("terminal frame");
    });
    let profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let prompt_profiles = profiles.clone();
    let writer = SharedWriter::default();
    let output = writer.clone();
    let runtime_input = input.clone();
    let runtime = thread::spawn(move || {
        run_inner_with_prompt_executor(
            runtime_input,
            writer,
            profiles,
            move |_| prompt_profiles.clone(),
            1,
            executor,
        )
        .expect("run provider");
    });
    finite_attempt::execute_first_on(&input, &output, prompt());
    let frames = wait_for_runtime_frames(&output, |frames| {
        frames.iter().any(|frame| {
            matches!(
                input_event(frame),
                Some(Event::ProviderResponseFinishedReported(finished))
                    if finished.agent_prompt_id.as_str() == "sp-1"
            )
        })
    });
    let terminal = frames
        .iter()
        .filter_map(|frame| match input_event(frame) {
            Some(Event::ProviderResponseFinishedReported(finished))
                if finished.agent_prompt_id.as_str() == "sp-1" =>
            {
                Some(finished)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(terminal.len(), 1);
    assert_eq!(
        terminal[0].failure_kind,
        Some(tau_proto::ProviderFailureKind::ContextWindowExceeded)
    );
    assert!(!frames.iter().any(|frame| matches!(
        input_event(frame),
        Some(Event::ProviderResponseUpdatedReported(update)) if update.status.is_some()
    )));
    input.push(encode_frames(&[HarnessOutputMessage::Disconnect(
        tau_proto::Disconnect {
            reason: Some("done".to_owned()),
        },
    )]));
    input.close();
    runtime.join().expect("runtime join");
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

/// Verifies every due attempt re-resolves mutable profile state while retaining
/// the startup-selected Responses mode: repaired credentials replace stale
/// captures, an opposite on-disk mode edit is ignored, deletion becomes
/// Unavailable, and a re-added profile is resolved as a fresh identity.
#[test]
fn finite_successors_reload_repaired_and_deleted_profile_state() {
    let old = OpenAiAuth {
        access_token: "old-token".to_owned(),
        ..chatgpt_auth()
    };
    let fresh = OpenAiAuth {
        access_token: "fresh-token".to_owned(),
        account_id: Some("account".to_owned()),
        ..chatgpt_auth()
    };
    let mut startup_profiles = profiles_with_chatgpt_auth(old.clone());
    let BuiltinProviderProfile::Chatgpt(startup_profile) = startup_profiles
        .providers
        .get_mut(&ProviderName::new(CHATGPT_PROVIDER_NAME))
        .expect("startup ChatGPT profile")
    else {
        unreachable!()
    };
    startup_profile.responses.responses_lite_compatibility = true;
    let mutable_profiles = Arc::new(Mutex::new(startup_profiles.clone()));
    let profiles_for_loader = Arc::clone(&mutable_profiles);
    let profiles_for_executor = Arc::clone(&mutable_profiles);
    let attempts = Arc::new(AtomicUsize::new(0));
    let executor_attempts = Arc::clone(&attempts);
    let executor: PromptExecutor = Arc::new(move |execution| {
        let attempt = executor_attempts.fetch_add(1, Ordering::SeqCst);
        match (attempt, &execution.job.backend) {
            (0, PromptBackend::Responses(config)) => {
                assert!(config.credentials_match("old-token", Some("account")));
                assert_eq!(config.mode(), CodexMode::LiteCompatibility);
                *profiles_for_executor.lock().expect("mutable profiles") =
                    profiles_with_chatgpt_auth(fresh.clone());
            }
            (1, PromptBackend::Responses(config)) => {
                assert!(config.credentials_match("fresh-token", Some("account")));
                assert_eq!(
                    config.mode(),
                    CodexMode::LiteCompatibility,
                    "retry must retain the startup mode after a standard-mode disk edit"
                );
                *profiles_for_executor.lock().expect("mutable profiles") =
                    BuiltinProviderProfiles::default();
            }
            (
                2,
                PromptBackend::Unavailable {
                    login_required: None,
                },
            ) => {
                *profiles_for_executor.lock().expect("mutable profiles") =
                    profiles_with_chatgpt_auth(fresh.clone());
            }
            (3, PromptBackend::Responses(config)) => {
                assert!(config.credentials_match("fresh-token", Some("account")));
                let mut writer = execution.frame_writer();
                writer
                    .send_report(HarnessInputMessage::emit_transient(
                        Event::ProviderResponseFinishedReported(simple_finished(
                            execution.job.agent_prompt_id,
                            execution.job.prompt.agent_id,
                            execution.job.prompt.originator,
                            "observed unavailable",
                        )),
                    ))
                    .expect("finish after re-addition");
                return;
            }
            _ => panic!("unexpected attempt/backend combination: {attempt}"),
        }
        send_worker_message(
            &execution.output_tx,
            &execution.output_waker,
            WorkerMessage::Retry {
                job: Box::new(execution.job),
                decision: RetryDecision::new(RetryClass::Transport),
                live_detail: None,
                canonical_unauthorized: false,
                terminal_backend: None,
            },
        )
        .expect("report finite failure");
    });
    let mut runtime = finite_attempt::FiniteProvider::start_with_runner(move |input, output| {
        run_inner_with_prompt_executor(
            input,
            output,
            startup_profiles,
            move |_| profiles_for_loader.lock().expect("profile loader").clone(),
            1,
            executor,
        )
        .map_err(|error| error.to_string())
    });
    let episode: tau_proto::AgentPromptId = "reload-1".parse().expect("episode");
    let mut previous = episode.clone();
    for ordinal in 1..=4 {
        let mut created = prompt();
        created.agent_prompt_id = format!("reload-{ordinal}")
            .parse()
            .expect("fresh attempt ID");
        let mode = if ordinal == 1 {
            tau_proto::ProviderAttemptPreparationMode::Initial
        } else {
            tau_proto::ProviderAttemptPreparationMode::Automatic {
                previous_agent_prompt_id: previous,
            }
        };
        let request = runtime.prepare(&created, episode.clone(), ordinal, mode);
        runtime.execute(&request, created.clone());
        let outcome = runtime.await_outcome(&created.agent_prompt_id);
        if ordinal < 4 {
            assert!(matches!(outcome, Event::ProviderAttemptFailedReported(_)));
        } else {
            assert!(matches!(
                outcome,
                Event::ProviderResponseFinishedReported(_)
            ));
        }
        previous = created.agent_prompt_id;
    }
    let frames = runtime.finish();
    assert_eq!(attempts.load(Ordering::SeqCst), 4);
    assert_eq!(
        frames
            .iter()
            .filter(|frame| matches!(
                input_event(frame),
                Some(Event::ProviderPromptSubmittedReported(_))
            ))
            .count(),
        4
    );
    assert_eq!(
        frames
            .iter()
            .filter(|frame| matches!(
                input_event(frame),
                Some(Event::ProviderResponseFinishedReported(_))
            ))
            .count(),
        1
    );
}

/// Termination boundary exercised by the mixed-state runtime fixture.
#[derive(Clone, Copy)]
enum MixedStateShutdown {
    /// Broadcast prompt cancellation while input remains open.
    GlobalCancel,
    /// Harness input EOF and provider-loop shutdown.
    Eof,
}

const MIXED_STATE_TIMEOUT: Duration = Duration::from_secs(2);

/// Global cancellation closes delayed, active-late-success, and queued work
/// once.
#[test]
fn global_cancel_closes_mixed_prompt_states_exactly_once() {
    finite_attempt::assert_mixed_state_shutdown(MixedStateShutdown::GlobalCancel);
}

/// Harness EOF closes delayed, active-late-success, and queued work once.
#[test]
fn eof_closes_mixed_prompt_states_exactly_once() {
    finite_attempt::assert_mixed_state_shutdown(MixedStateShutdown::Eof);
}

/// A real Chat Completions transport repetition reaches the production
/// executor/runtime as one local deterministic terminal with no reschedule.
#[test]
fn real_repetition_failure_finishes_once_without_scheduler_retry() {
    let listener =
        path_std_net::TcpListener::bind(("127.0.0.1", 0)).expect("bind repetition server");
    let address = listener.local_addr().expect("repetition server address");
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept repetition request");
        let mut request = [0_u8; 8192];
        let _ = socket.read(&mut request).expect("read repetition request");
        let event = serde_json::json!({
            "choices": [{
                "delta": { "content": ".".repeat(1024) },
                "finish_reason": null
            }]
        });
        let body = format!("data: {event}\n\n");
        write!(
            socket,
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .expect("write repetition response");
    });
    let input = BlockingInput::default();
    let mut created = prompt();
    created.agent_prompt_id = "real-terminal"
        .parse::<tau_proto::AgentPromptId>()
        .expect("known-safe AgentPromptId must be valid");
    created.model = model_id("generic", "generic-model");
    input.push(encode_frames(&[]));
    let mut profiles = BuiltinProviderProfiles::default();
    profiles.providers.insert(
        ProviderName::new("generic"),
        BuiltinProviderProfile::ChatCompletions(ChatCompletionsProvider {
            base_url: format!("http://{address}"),
            api_key: "key".to_owned(),
            models: vec![chat_model("generic-model")],
            ..ChatCompletionsProvider::default()
        }),
    );
    let prompt_profiles = profiles.clone();
    let writer = SharedWriter::default();
    let output = writer.clone();
    let runtime_input = input.clone();
    let runtime = thread::spawn(move || {
        run_inner_with_prompt_executor(
            runtime_input,
            writer,
            profiles,
            move |_| prompt_profiles.clone(),
            1,
            production_prompt_executor(),
        )
        .expect("run production provider");
    });
    finite_attempt::execute_first_on(&input, &output, created);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let frames = try_decode_frames(&output.bytes()).unwrap_or_default();
        if frames.iter().any(|frame| {
            matches!(
                input_event(frame),
                Some(Event::ProviderResponseFinishedReported(finished))
                    if finished.agent_prompt_id.as_str() == "real-terminal"
            )
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "real deterministic terminal did not finish"
        );
        thread::yield_now();
    }
    input.push(encode_frames(&[HarnessOutputMessage::Disconnect(
        tau_proto::Disconnect {
            reason: Some("done".to_owned()),
        },
    )]));
    input.close();
    runtime.join().expect("production runtime join");
    server.join().expect("repetition server join");
    let frames = decode_frames(&output.bytes());
    let finished = frames
        .iter()
        .filter_map(|frame| match input_event(frame) {
            Some(Event::ProviderResponseFinishedReported(finished))
                if finished.agent_prompt_id.as_str() == "real-terminal" =>
            {
                Some(finished)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(finished.len(), 1);
    assert_eq!(
        finished[0].stop_reason,
        tau_proto::ProviderStopReason::RepetitionDetected
    );
    assert!(frames.iter().all(|frame| !matches!(
        input_event(frame),
        Some(Event::ProviderResponseUpdatedReported(update))
            if update.agent_prompt_id.as_str() == "real-terminal"
                && update.status.as_ref().is_some_and(|status|
                    status.text.contains("next attempt"))
    )));
}

/// Ensures a retry outcome arriving after targeted cancellation is completed as
/// canceled instead of being scheduled and resurrecting the logical prompt.
#[test]
fn late_retry_after_targeted_cancel_is_not_rescheduled() {
    let input = BlockingInput::default();
    input.push(encode_frames(&[]));
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    let release_rx = Mutex::new(release_rx);
    let executor: PromptExecutor = Arc::new(move |execution| {
        started_tx.send(()).expect("report worker start");
        release_rx
            .lock()
            .expect("release receiver lock")
            .recv()
            .expect("release worker");
        send_worker_message(
            &execution.output_tx,
            &execution.output_waker,
            WorkerMessage::Retry {
                job: Box::new(execution.job),
                decision: RetryDecision::new(RetryClass::Transport),
                live_detail: None,
                canonical_unauthorized: false,
                terminal_backend: Some(ProviderBackend {
                    kind: ProviderBackendKind::PublicResponses,
                    base_url: "https://responses.example/v1".to_owned(),
                    transport: ProviderBackendTransport::HttpSse,
                    stale_chain_fallback: false,
                }),
            },
        )
        .expect("return late retry");
    });
    let profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let prompt_profiles = profiles.clone();
    let writer = SharedWriter::default();
    let output = writer.clone();
    let runtime_input = input.clone();
    let runtime = thread::spawn(move || {
        run_inner_with_prompt_executor(
            runtime_input,
            writer,
            profiles,
            move |_| prompt_profiles.clone(),
            1,
            executor,
        )
        .expect("run provider");
    });
    finite_attempt::execute_first_on(&input, &output, prompt());
    started_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("worker start");
    input.push(encode_frames(&[live_event(
        12,
        Event::UiCancelPrompt(tau_proto::UiCancelPrompt {
            session_id: tau_proto::SessionId::parse("test-session")
                .expect("known-safe SessionId must be valid"),
            target_agent_id: None,
            agent_prompt_id: Some(
                "sp-1"
                    .parse::<tau_proto::AgentPromptId>()
                    .expect("known-safe AgentPromptId must be valid"),
            ),
        }),
    )]));
    input.wait_for_reader_waiting(Duration::from_secs(1));
    release_tx.send(()).expect("release retry outcome");

    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let frames = try_decode_frames(&output.bytes()).unwrap_or_default();
        if frames.iter().any(|frame| {
            matches!(
                input_event(frame),
                Some(Event::ProviderResponseFinishedReported(finished))
                    if finished.agent_prompt_id.as_str() == "sp-1"
                        && finished.error.as_deref() == Some("(cancelled by harness)")
            )
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "late retry did not finish canceled"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let frames = decode_frames(&output.bytes());
    let canceled = frames
        .iter()
        .filter_map(|frame| match input_event(frame) {
            Some(Event::ProviderResponseFinishedReported(finished))
                if finished.agent_prompt_id.as_str() == "sp-1"
                    && finished.error.as_deref() == Some("(cancelled by harness)") =>
            {
                Some(finished)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        canceled.len(),
        1,
        "targeted cancel must finish exactly once"
    );
    assert!(
        canceled[0]
            .backend
            .as_ref()
            .is_some_and(|backend| { backend.kind == ProviderBackendKind::PublicResponses })
    );
    input.push(encode_frames(&[HarnessOutputMessage::Disconnect(
        tau_proto::Disconnect {
            reason: Some("done".to_owned()),
        },
    )]));
    input.close();
    runtime.join().expect("runtime join");
}

/// Ensures worker output wakes the provider loop without waiting for worker
/// completion.
#[test]
fn worker_output_wakes_loop_before_prompt_done() {
    // Regression coverage for the event-driven provider loop: a worker output
    // frame must wake the main loop as soon as it is enqueued. If the loop only
    // woke for `PromptDone`, this test would time out while the fake worker is
    // deliberately blocked after flushing its output.
    let input = BlockingInput::default();
    input.push(encode_frames(&[]));
    let input_control = input.clone();
    let executor_started = Arc::new((Mutex::new(false), Condvar::new()));
    let executor_emit = Arc::new((Mutex::new(false), Condvar::new()));
    let release_worker = Arc::new((Mutex::new(false), Condvar::new()));
    let executor_started_worker = executor_started.clone();
    let executor_emit_worker = executor_emit.clone();
    let executor_release = release_worker.clone();
    let executor: PromptExecutor = Arc::new(move |execution| {
        let (lock, cv) = &*executor_started_worker;
        *lock.lock().expect("started lock") = true;
        cv.notify_all();

        let (lock, cv) = &*executor_emit_worker;
        let mut emit = lock.lock().expect("emit lock");
        while !*emit {
            emit = cv.wait(emit).expect("wait to emit");
        }
        drop(emit);

        let mut writer = execution.frame_writer();
        write_prompt_submitted(
            &execution.job.agent_prompt_id,
            &execution.job.prompt.originator,
            &mut writer,
        )
        .expect("submitted");

        let (lock, cv) = &*executor_release;
        let mut released = lock.lock().expect("release lock");
        while !*released {
            released = cv.wait(released).expect("wait for release");
        }
    });

    let profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let prompt_profiles = profiles.clone();
    let writer = SharedWriter::default();
    let output = writer.clone();
    let (result_tx, result_rx) = mpsc::channel();
    let runner = thread::spawn(move || {
        let result = run_inner_with_prompt_executor(
            input,
            writer,
            profiles,
            move |_| prompt_profiles.clone(),
            1,
            executor,
        )
        .map_err(|error| error.to_string());
        let _ = result_tx.send(result);
    });
    finite_attempt::execute_first_on(&input_control, &output, prompt());

    let (lock, cv) = &*executor_started;
    let mut started = lock.lock().expect("started lock");
    while !*started {
        started = cv.wait(started).expect("wait for worker start");
    }
    drop(started);
    input_control.wait_for_reader_waiting(Duration::from_secs(1));
    thread::sleep(Duration::from_millis(25));

    let (lock, cv) = &*executor_emit;
    *lock.lock().expect("emit lock") = true;
    cv.notify_all();

    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let frames = decode_frames(&output.bytes());
        if frames.iter().any(|frame| {
            matches!(
                input_event(frame),
                Some(Event::ProviderPromptSubmittedReported(_))
            )
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "worker output did not wake provider loop before PromptDone; frames: {frames:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }

    let (lock, cv) = &*release_worker;
    *lock.lock().expect("release lock") = true;
    cv.notify_all();
    input_control.close();
    result_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("provider runner result before timeout")
        .expect("run provider extension");
    runner.join().expect("provider runner thread");
}

/// Replayed prompt creation is historical state and must not repeat provider
/// side effects after the extension subscribes to live events.
#[test]
fn replayed_prompt_creation_does_not_start_executor_or_emit_prompt_events() {
    let input = encode_frames(&[
        replay_event(10, Event::AgentPromptCreated(prompt())),
        replay_event(
            11,
            Event::AgentProviderAttemptPrepareRequested(finite_attempt::initial_preparation(
                &prompt(),
                "replayed-admission",
            )),
        ),
        replay_event(
            12,
            Event::AgentProviderAttemptExecuteRequested(tau_proto::ProviderAttemptExecute {
                admission_id: "replayed-admission".to_owned(),
                prompt: prompt(),
            }),
        ),
        HarnessOutputMessage::Disconnect(tau_proto::Disconnect {
            reason: Some("done".to_owned()),
        }),
    ]);
    let executor_calls = Arc::new(AtomicUsize::new(0));
    let executor_calls_for_worker = executor_calls.clone();
    let executor: PromptExecutor = Arc::new(move |_| {
        executor_calls_for_worker.fetch_add(1, Ordering::SeqCst);
    });

    let profiles = profiles_with_chatgpt_auth(chatgpt_auth());
    let prompt_profiles = profiles.clone();
    let writer = SharedWriter::default();
    let output = writer.clone();
    run_inner_with_prompt_executor(
        Cursor::new(input),
        writer,
        profiles,
        move |_| prompt_profiles.clone(),
        1,
        executor,
    )
    .expect("run provider extension");

    assert_eq!(executor_calls.load(Ordering::SeqCst), 0);
    let frames = decode_frames(&output.bytes());
    assert!(
        frames.iter().all(|frame| {
            !matches!(
                input_event(frame),
                Some(
                    Event::ProviderPromptSubmittedReported(_)
                        | Event::ProviderResponseUpdatedReported(_)
                        | Event::ProviderResponseFinishedReported(_)
                        | Event::ProviderAttemptFailedReported(_)
                        | Event::ProviderAttemptAdmissionReported(_)
                )
            )
        }),
        "replayed prompt must not emit provider prompt effects: {frames:?}"
    );
}

/// Replayed session-directory facts are current-state catch-up and must still
/// control whether later live prompts may write provider diagnostics.
#[test]
fn replayed_session_dir_controls_live_prompt_debug_policy() {
    for (status, expected_debug) in [
        (tau_proto::SessionDirStatus::New, true),
        (tau_proto::SessionDirStatus::Ephemeral, false),
    ] {
        let observed_debug = Arc::new(Mutex::new(None));
        let observed_debug_for_worker = observed_debug.clone();
        let executor: PromptExecutor = Arc::new(move |execution| {
            *observed_debug_for_worker
                .lock()
                .expect("observed debug lock") = Some(execution.job.debug_provider_requests);
            execution
                .frame_writer()
                .send_report(HarnessInputMessage::emit_transient(
                    Event::ProviderResponseFinishedReported(simple_finished(
                        execution.job.agent_prompt_id.clone(),
                        execution.job.prompt.agent_id.clone(),
                        execution.job.prompt.originator.clone(),
                        "done",
                    )),
                ))
                .expect("terminal");
        });

        let profiles = profiles_with_chatgpt_auth(chatgpt_auth());
        let mut runtime = finite_attempt::FiniteProvider::start(profiles, 1, executor);
        runtime.send(replay_event(
            10,
            Event::HarnessSessionDir(session_dir(status)),
        ));
        runtime.execute_first(prompt());
        runtime.await_outcome(&prompt().agent_prompt_id);
        runtime.finish();

        assert_eq!(
            *observed_debug.lock().expect("observed debug lock"),
            Some(expected_debug),
            "session status should map to debug policy"
        );
    }
}

/// Production startup captures only the initial scoped Configure map, resolves
/// references before model publication, and never exposes the resolved value.
#[test]
fn provider_startup_declares_exact_subscriptions_and_models_before_ready() {
    // Provider model snapshots need to reach the harness during startup so
    // model/role UI state is available immediately after all extensions are
    // ready.
    let writer = SharedWriter::default();
    let output = writer.clone();
    run_with_auth(Cursor::new(encode_frames(&[])), writer, chatgpt_auth())
        .expect("run provider extension");

    let frames = decode_frames(&output.bytes());
    assert!(
        matches!(
            &frames[0],
            HarnessInputMessage::Hello(hello)
                if hello.client_kind == ClientKind::Provider
                    && hello.client_name.as_str() == EXTENSION_NAME
                    && hello.capabilities.contains(&tau_proto::PeerCapability::ProviderAttemptAdmission)
        ),
        "first frame should be provider hello: {frames:?}"
    );
    let subscribe_frames = frames
        .iter()
        .filter_map(|frame| match frame {
            HarnessInputMessage::Subscribe(subscribe) => Some(subscribe),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        subscribe_frames.len(),
        1,
        "provider should emit one startup Subscribe frame: {frames:?}",
    );
    assert_eq!(
        subscribe_frames[0].live_selectors,
        [
            tau_proto::EventSelector::Exact(EventName::AGENT_PROMPT_PREWARM_REQUESTED),
            tau_proto::EventSelector::Exact(EventName::AGENT_CACHE_REFRESH_REQUESTED),
            tau_proto::EventSelector::Exact(EventName::AGENT_CACHE_REFRESH_CANCEL_REQUESTED),
            tau_proto::EventSelector::Exact(EventName::HARNESS_SESSION_DIR),
            tau_proto::EventSelector::Exact(EventName::UI_CANCEL_PROMPT),
            tau_proto::EventSelector::Exact(EventName::SESSION_SHUTDOWN),
            tau_proto::EventSelector::Exact(EventName::TOOL_CANCEL_REQUEST),
        ],
        "provider startup subscriptions must stay exact and exclude ordinary prompt routing",
    );
    assert_eq!(
        subscribe_frames[0].historical_selectors,
        [tau_proto::EventSelector::Exact(
            EventName::HARNESS_SESSION_DIR
        )],
        "provider must request the current session-dir catch-up snapshot for restore-time debug policy",
    );

    let models_index = frames
        .iter()
        .position(|frame| {
            matches!(
                frame,
                HarnessInputMessage::Emit(emit)
                    if !emit.persist
                        && matches!(
                             emit.event.as_ref(),
                             Event::ProviderModelsDeclared(updated)
                                 if model_ids(&updated.models)
                                    .starts_with(&["chatgpt/gpt-6-sol".to_owned()])
                         )
            )
        })
        .unwrap_or_else(|| panic!("startup frames should announce provider models: {frames:?}"));
    let ready_index = frames
        .iter()
        .position(|frame| matches!(frame, HarnessInputMessage::Ready(_)))
        .unwrap_or_else(|| panic!("startup frames should end with Ready: {frames:?}"));
    assert!(
        models_index < ready_index,
        "provider models must be announced before Ready: {frames:?}",
    );
}

/// The legacy observer event cannot independently authorize finite execution,
/// even when delivered live rather than as historical catch-up.
#[test]
fn live_prompt_created_observation_does_not_authorize_execution() {
    let input = encode_frames(&[
        live_event(11, Event::AgentPromptCreated(prompt())),
        HarnessOutputMessage::Disconnect(tau_proto::Disconnect {
            reason: Some("done".to_owned()),
        }),
    ]);
    let writer = SharedWriter::default();
    let output = writer.clone();
    run_with_auth(Cursor::new(input), writer, OpenAiAuth::default())
        .expect("run provider extension");

    let frames = decode_frames(&output.bytes());
    let submitted = frames.iter().position(|frame| {
        matches!(
            input_event(frame),
            Some(Event::ProviderPromptSubmittedReported(submitted))
                if submitted.agent_prompt_id.as_str() == "sp-1"
        )
    });
    assert!(
        submitted.is_none(),
        "only a ready execution grant authorizes submission"
    );
    assert!(
        frames.iter().all(|frame| !matches!(
            input_event(frame),
            Some(Event::ProviderResponseFinishedReported(finished))
                if finished.agent_prompt_id.as_str() == "sp-1"
        )),
        "an observer event must not manufacture an attempt terminal"
    );
}
