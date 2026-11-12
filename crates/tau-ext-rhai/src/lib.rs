//! Rhai scripting extension for trusted local Tau event hooks.
//!
//! The extension keeps Tau protocol handling in Rust and exposes delivered
//! events to Rhai scripts as JSON-shaped maps matching Serde's JSON form.
//! Component boundaries are summarized in `ARCH-tau-ext-rhai`.
//! Runtime concurrency and shell-worker supervision follow
//! `ARCH-tau-ext-rhai`.

use ciborium::value as path_ciborium_value;

mod shell;

#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io::{Read, Write};
use std::num::NonZeroI64;
use std::path::PathBuf;
use std::rc::Rc;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::mpsc::Sender as TestSender;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use rhai::{Array, Dynamic, Engine, EvalAltResult, FnPtr, ImmutableString, Map, Scope};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tau_client::{
    ClientHandle, ClientResult, ExtensionBuilder, ManualExtensionRuntime, ManualRuntimeInput,
    ManualRuntimePoll, ManualRuntimeWaker, TauExtension, TauExtensionRunner,
};
use tau_proto::{
    CborValue, Configure, Event, EventSelector, HarnessInputMessage, HarnessOutputMessage,
    InterceptAction, InterceptionPriority, NoticeLevel, PromptOriginator, ToolError, ToolGroup,
    ToolGroupName, ToolName, ToolRegistrationDeclared, ToolResult, ToolResultKind, ToolSpec,
    ToolStarted, ToolType, UnixMicros,
};

/// `tracing` target for events emitted from this extension.
pub const LOG_TARGET: &str = "rhai";

/// Maximum simultaneously pending Rhai-spawned shell jobs per extension.
const MAX_PENDING_SHELL_JOBS: usize = 32;

/// Maximum shell timeout accepted from scripts.
const MAX_SHELL_TIMEOUT_SECS: i64 = 24 * 60 * 60;

/// Maximum time to wait for a canceled shell worker to finish shutdown.
const SHELL_SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Test-only observation that production detached admission reached overload.
#[cfg(test)]
static DETACHED_OUTPUT_OVERLOADED: AtomicBool = AtomicBool::new(false);

/// Test-only notification installed by production FIFO saturation fixtures.
#[cfg(test)]
static DETACHED_OUTPUT_OVERLOAD_NOTIFY: Mutex<Option<TestSender<()>>> = Mutex::new(None);

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ExtConfig {
    /// Rhai script path. Absolute paths are preferred; relative paths are
    /// resolved by the extension process current working directory.
    script: Option<PathBuf>,
    /// JSON-compatible user variables passed to `init(config)`.
    vars: serde_json::Value,
    /// Script execution limits.
    limits: Limits,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Limits {
    /// Maximum Rhai operations before aborting a callback.
    max_operations: Option<u64>,
    /// Maximum nested Rhai function calls.
    max_call_levels: Option<usize>,
    /// Maximum expression nesting depth during parsing. Zero disables the
    /// limit.
    max_expr_depth: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct InitOutput {
    subscribe: Vec<EventSelector>,
    intercept: Vec<InitIntercept>,
    ready_message: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InitIntercept {
    selectors: Vec<EventSelector>,
    priority: InterceptionPriority,
}

/// Runtime events consumed by the single-threaded Rhai interpreter loop.
enum RuntimeInput {
    /// Completion of an asynchronously spawned shell job.
    ShellComplete(ShellCompletion),
}

/// Cloneable side-channel sender that wakes the runtime after enqueueing work.
#[derive(Clone)]
struct RuntimeInputSender {
    /// Channel carrying side-channel runtime work.
    tx: Sender<RuntimeInput>,
    /// Wake handle shared with the manual protocol runtime.
    waker: ManualRuntimeWaker,
}

/// Outbound protocol adapter used by Rhai host callbacks and shell completions.
#[derive(Clone)]
struct Output {
    /// Cloneable tau-client writer handle.
    handle: ClientHandle,
}

/// Phase-sensitive host state shared with Rhai host-function closures.
#[derive(Default)]
struct HostState {
    /// True only while `init(config)` is running.
    init_active: bool,
    /// Tool groups staged by `register_tool_group` during init.
    groups: HashMap<ToolGroupName, StagedToolGroup>,
    /// Tool registrations staged by `register_tool` during init.
    tools: Vec<StagedTool>,
    /// Most recently allocated host-local shell job id.
    last_shell_job_id: Option<ShellJobId>,
    /// Shell jobs known to the runtime but not yet completed.
    shell_jobs: HashMap<ShellJobId, PendingShellJob>,
}

impl HostState {
    /// Allocate the next positive host-local shell job id without wrapping.
    fn allocate_shell_job_id(&mut self) -> Result<ShellJobId, String> {
        let id = match self.last_shell_job_id {
            Some(previous) => previous
                .get()
                .checked_add(1)
                .and_then(NonZeroI64::new)
                .map(ShellJobId),
            None => NonZeroI64::new(1).map(ShellJobId),
        }
        .ok_or_else(|| "shell job id space exhausted".to_owned())?;
        self.last_shell_job_id = Some(id);
        Ok(id)
    }
}

/// A tool group staged by a script during init.
#[derive(Clone)]
struct StagedToolGroup {
    /// Validated Tau tool group name.
    name: ToolGroupName,
    /// Optional group prompt fragment, reserved for future Rhai API growth.
    prompt_fragment: Option<tau_proto::PromptFragment>,
}

/// A tool registration staged by a script during init.
#[derive(Clone)]
struct StagedTool {
    /// Metadata exposed to Tau's tool registry.
    spec: ToolSpec,
    /// Optional group name referenced by the tool spec map.
    group: Option<ToolGroupName>,
    /// Rhai function pointer invoked for live owned `tool.started` events.
    handler: FnPtr,
}

/// Tool-call context saved while an async shell job defers completion.
#[derive(Clone)]
struct PendingToolCall {
    /// Stable Tau tool call id.
    call_id: tau_proto::ToolCallId,
    /// Registered tool name.
    tool_name: ToolName,
    /// Protocol tool kind.
    tool_type: ToolType,
    /// Prompt originator echoed in terminal tool events.
    originator: PromptOriginator,
}

/// Shell job state kept until the worker thread reports completion.
struct PendingShellJob {
    /// Command string passed to the host shell.
    command: String,
    /// Optional Rhai callback invoked with `(result, job)` on completion.
    on_complete: Option<FnPtr>,
    /// Optional tool call waiting for this job's result.
    tool_call: Option<PendingToolCall>,
    /// Whether this job token has already been returned from a tool handler.
    tool_claimed: bool,
    /// JSON-compatible user metadata copied into the job map.
    tag: Option<Dynamic>,
    /// Cancellation and process-group handle shared with the shell worker.
    cancel: shell::ShellCancel,
    /// Worker thread running the shell command.
    join_handle: std::thread::JoinHandle<()>,
    /// Notification signaled by the worker immediately before it exits.
    join_finished: ShellWorkerJoin,
}

/// Completion notification for bounded shell worker joins.
#[derive(Clone, Default)]
struct ShellWorkerJoin {
    /// Shared state protected by the same mutex as its condition variable.
    inner: Arc<ShellWorkerJoinInner>,
}

/// Shared state for `ShellWorkerJoin`.
#[derive(Default)]
struct ShellWorkerJoinInner {
    /// Whether the worker has finished.
    finished: Mutex<bool>,
    /// Condition notified when the worker finishes.
    changed: Condvar,
}

impl ShellWorkerJoin {
    /// Mark the worker as finished and wake shutdown waiters.
    fn mark_finished(&self) {
        *self
            .inner
            .finished
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = true;
        self.inner.changed.notify_all();
    }

    /// Wait up to `timeout` for the worker to finish.
    fn wait_timeout(&self, timeout: Duration) -> bool {
        let finished = self
            .inner
            .finished
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let wait = self
            .inner
            .changed
            .wait_timeout_while(finished, timeout, |finished| !*finished)
            .unwrap_or_else(|poison| poison.into_inner());
        *wait.0
    }
}

/// Checked positive identity for one host-local asynchronous shell job.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ShellJobId(NonZeroI64);

impl ShellJobId {
    /// Return this identity in Rhai's signed integer representation.
    fn as_rhai_int(self) -> i64 {
        self.0.get()
    }

    /// Return this identity for diagnostics that retain the existing decimal
    /// form.
    fn get(self) -> i64 {
        self.0.get()
    }
}

impl std::fmt::Display for ShellJobId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.get().fmt(formatter)
    }
}

/// Rhai-visible token identifying an asynchronous host shell job.
#[derive(Clone, Debug)]
struct ShellJob {
    /// Checked host-local shell job identity.
    id: ShellJobId,
}

/// Completion message sent from shell worker threads to the interpreter loop.
struct ShellCompletion {
    /// Completed host-local shell job identity.
    job_id: ShellJobId,
    /// Structured shell outcome.
    result: shell::ShellResult,
}

type HostStateRef = Rc<RefCell<HostState>>;

struct ScriptRuntime {
    engine: Engine,
    ast: rhai::AST,
    scope: Scope<'static>,
    host_state: HostStateRef,
    tools: HashMap<ToolName, FnPtr>,
    wire_to_local_tools: HashMap<ToolName, ToolName>,
}

/// Tau-client declaration for the config-gated Rhai runtime.
struct RhaiExtension;

impl TauExtension for RhaiExtension {
    type State = ();

    fn name(&self) -> &'static str {
        "tau-ext-rhai"
    }

    fn register(self, builder: &mut ExtensionBuilder<Self::State>) {
        builder.build_identity(tau_client::package_build_identity!());
    }
}

impl Output {
    /// Creates an outbound adapter around a tau-client handle.
    fn new(handle: ClientHandle) -> Self {
        Self { handle }
    }

    /// Enqueues one outbound protocol frame without waiting for writer flush.
    fn send(&self, message: HarnessInputMessage) {
        #[cfg(test)]
        if matches!(
            self.handle.send_detached(message),
            Err(tau_client::ClientError::Overloaded)
        ) {
            DETACHED_OUTPUT_OVERLOADED.store(true, Ordering::Release);
            if let Some(notify) = DETACHED_OUTPUT_OVERLOAD_NOTIFY
                .lock()
                .expect("detached overload notification")
                .as_ref()
            {
                let _ = notify.send(());
            }
        }
        #[cfg(not(test))]
        let _ = self.handle.send_detached(message);
    }

    /// Enqueues one durable or transient event frame.
    fn emit(&self, event: Event, persist: bool) {
        self.send(HarnessInputMessage::emit_with_persist(event, persist));
    }

    /// Enqueues one routine notice request.
    fn request_notice(&self, message: impl Into<String>, level: NoticeLevel) {
        let _ = self.handle.request_notice_detached(message, level);
    }

    /// Publishes one successful terminal tool report through ordered output.
    fn report_tool_result(&self, result: ToolResult) -> ClientResult {
        self.handle.report_tool_result(result)
    }

    /// Publishes one failed terminal tool report through ordered output.
    fn report_tool_error(&self, error: ToolError) -> ClientResult {
        self.handle.report_tool_error(error)
    }

    /// Publishes one intercept reply through ordered output.
    fn intercept_reply(&self, action: InterceptAction) -> ClientResult {
        self.handle.intercept_reply(action)
    }
}

impl RuntimeInputSender {
    /// Creates a sender that wakes `manual` after enqueueing runtime work.
    fn new(tx: Sender<RuntimeInput>, waker: ManualRuntimeWaker) -> Self {
        Self { tx, waker }
    }

    /// Sends one input to the runtime loop and wakes it if the send succeeded.
    fn send(&self, input: RuntimeInput) {
        if self.tx.send(input).is_ok() {
            self.waker.wake();
        }
    }
}

/// Run the extension over stdio.
///
/// # Errors
///
/// Returns protocol I/O and worker-thread failures from the extension run.
pub fn run_stdio() -> Result<(), Box<dyn Error>> {
    tau_client::init_logging_for(LOG_TARGET);
    tracing::info!(
        target: LOG_TARGET,
        package = env!("CARGO_PKG_NAME"),
        version = env!("CARGO_PKG_VERSION"),
        revision = tau_client::package_build_identity!().revision.as_deref().unwrap_or("unknown"),
        "extension startup identity"
    );
    run(std::io::stdin(), std::io::stdout())
}

/// Run the extension over the supplied reader/writer pair.
///
/// # Errors
///
/// Returns protocol I/O failures, initial output failures, or reader/writer
/// worker failures encountered while serving the supplied streams.
pub fn run<R, W>(reader: R, writer: W) -> Result<(), Box<dyn Error>>
where
    R: Read + Send + 'static,
    W: Write + Send + 'static,
{
    let mut manual = TauExtensionRunner::new(RhaiExtension).start_manual_loop_deferred_startup(
        reader,
        writer,
        (),
    )?;
    let configure = match read_initial_config(&mut manual) {
        Ok(Some(configure)) => configure,
        Ok(None) => {
            manual.finish()?;
            return Ok(());
        }
        Err(error) => {
            let _ = manual.finish();
            return Err(error);
        }
    };

    let (runtime_tx, runtime_rx) = mpsc::channel::<RuntimeInput>();
    let output = Output::new(manual.handle());
    let runtime_sender = RuntimeInputSender::new(runtime_tx.clone(), manual.waker());
    let runtime =
        match load_initial_runtime(&configure, &mut manual, output.clone(), runtime_sender) {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = manual.finish();
                return Err(error);
            }
        };
    let loop_result = drive_runtime_loop(runtime, &mut manual, runtime_rx, &output);

    drop(runtime_tx);
    drop(output);
    let finish_result = manual.finish();
    match (loop_result, finish_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), _) => Err(error),
        (_, Err(error)) => Err(Box::new(error)),
    }
}

fn load_initial_runtime(
    configure: &Configure,
    manual: &mut ManualExtensionRuntime<()>,
    output: Output,
    runtime_sender: RuntimeInputSender,
) -> Result<Option<ScriptRuntime>, Box<dyn Error>> {
    match load_runtime(configure, output.clone(), runtime_sender) {
        Ok((mut runtime, init, config_json)) => {
            let prepared = match prepare_init_messages(manual, &mut runtime, init) {
                Ok(prepared) => prepared,
                Err(error) => {
                    let message = error.to_string();
                    tracing::warn!(target: LOG_TARGET, "rhai disabled");
                    send_config_error(manual, message)?;
                    return Ok(None);
                }
            };
            send_init_messages(manual, prepared)?;
            runtime.start(config_json, &output);
            tracing::info!(target: LOG_TARGET, enabled = true, "rhai configured");
            Ok(Some(runtime))
        }
        Err(message) => {
            tracing::warn!(target: LOG_TARGET, "rhai disabled");
            send_config_error(manual, message)?;
            Ok(None)
        }
    }
}

fn drive_runtime_loop(
    mut runtime: Option<ScriptRuntime>,
    manual: &mut ManualExtensionRuntime<()>,
    runtime_rx: Receiver<RuntimeInput>,
    output: &Output,
) -> Result<(), Box<dyn Error>> {
    let mut reader_closed = false;
    let mut shell_channel_closed = false;
    loop {
        let should_stop =
            drain_one_harness_input(&mut runtime, manual, output, &mut reader_closed)?;
        drain_shell_completions(
            runtime.as_mut(),
            &runtime_rx,
            output,
            &mut shell_channel_closed,
        )?;
        if should_stop {
            break;
        }
        if reader_closed
            && runtime
                .as_ref()
                .is_none_or(|runtime| !runtime.has_pending_shell_jobs())
        {
            break;
        }

        if reader_closed {
            match runtime_rx.recv() {
                Ok(RuntimeInput::ShellComplete(completion)) => {
                    if let Some(runtime) = runtime.as_mut() {
                        runtime.on_shell_complete(completion, output)?;
                    }
                }
                Err(_) => {
                    break;
                }
            }
            continue;
        }

        if shell_channel_closed {
            let input = manual.recv()?;
            if handle_runtime_input(&mut runtime, input, output, &mut reader_closed)? {
                break;
            }
        } else {
            manual.wait_for_wake();
        }
    }
    Ok(())
}

fn drain_one_harness_input(
    runtime: &mut Option<ScriptRuntime>,
    manual: &mut ManualExtensionRuntime<()>,
    output: &Output,
    reader_closed: &mut bool,
) -> Result<bool, Box<dyn Error>> {
    match manual.try_recv()? {
        ManualRuntimePoll::Message(message) => handle_harness_message(runtime, message, output),
        ManualRuntimePoll::InputClosed => {
            *reader_closed = true;
            Ok(false)
        }
        ManualRuntimePoll::Empty => Ok(false),
    }
}

fn handle_runtime_input(
    runtime: &mut Option<ScriptRuntime>,
    input: ManualRuntimeInput,
    output: &Output,
    reader_closed: &mut bool,
) -> Result<bool, Box<dyn Error>> {
    match input {
        ManualRuntimeInput::Message(message) => handle_harness_message(runtime, message, output),
        ManualRuntimeInput::InputClosed => {
            *reader_closed = true;
            Ok(false)
        }
        ManualRuntimeInput::Timeout => Ok(false),
    }
}

fn drain_shell_completions(
    mut runtime: Option<&mut ScriptRuntime>,
    runtime_rx: &Receiver<RuntimeInput>,
    output: &Output,
    shell_channel_closed: &mut bool,
) -> Result<(), Box<dyn Error>> {
    loop {
        match runtime_rx.try_recv() {
            Ok(RuntimeInput::ShellComplete(completion)) => {
                if let Some(runtime) = runtime.as_deref_mut() {
                    runtime.on_shell_complete(completion, output)?;
                }
            }
            Err(mpsc::TryRecvError::Empty) => return Ok(()),
            Err(mpsc::TryRecvError::Disconnected) => {
                *shell_channel_closed = true;
                return Ok(());
            }
        }
    }
}

fn handle_harness_message(
    runtime: &mut Option<ScriptRuntime>,
    message: HarnessOutputMessage,
    output: &Output,
) -> Result<bool, Box<dyn Error>> {
    match message {
        HarnessOutputMessage::Deliver(delivery) => {
            let (event, replay, recorded_at) = delivery.into_parts();
            if let Some(runtime) = runtime.as_mut() {
                runtime.on_delivered_event(event, replay, recorded_at, output)?;
            }
            Ok(false)
        }
        HarnessOutputMessage::InterceptRequest(req) => {
            let action = runtime
                .as_mut()
                .map(|runtime| runtime.on_intercept(*req.event, req.persist, output))
                .unwrap_or_else(|| InterceptAction::Pass(None));
            output.intercept_reply(action)?;
            Ok(false)
        }
        HarnessOutputMessage::Disconnect(_) => {
            if let Some(runtime) = runtime.as_mut() {
                runtime.cancel_and_join_pending_shell_jobs();
            }
            Ok(true)
        }
        HarnessOutputMessage::Configure(_)
        | HarnessOutputMessage::AgentPromptCreatedResult(_)
        | HarnessOutputMessage::RenderedSystemPromptResult(_)
        | HarnessOutputMessage::RenderedPromptResult(_)
        | HarnessOutputMessage::RenderedToolDefinitionsResult(_)
        | HarnessOutputMessage::CurrentSessionResult(_)
        | HarnessOutputMessage::SessionAgentListResult(_)
        | HarnessOutputMessage::UnloadSessionAgentResult(_)
        | HarnessOutputMessage::ExtensionDataResult(_)
        | HarnessOutputMessage::BridgeReceiverResult(_)
        | HarnessOutputMessage::MessageAcceptanceResult(_)
        | HarnessOutputMessage::MessagePendingResult(_)
        | HarnessOutputMessage::ArtifactResult(_)
        | HarnessOutputMessage::CliMessageResult(_)
        | HarnessOutputMessage::ExternalAgentMessageResult(_)
        | HarnessOutputMessage::ExternalAgentMessageAuthResult(_)
        | HarnessOutputMessage::PeerSessionProbeResult(_)
        | HarnessOutputMessage::UiQuitDispositionChanged(_)
        | HarnessOutputMessage::UiQuitResult(_)
        | HarnessOutputMessage::SessionAccepted(_) => Ok(false),
    }
}

fn read_initial_config(
    manual: &mut ManualExtensionRuntime<()>,
) -> Result<Option<Configure>, Box<dyn Error>> {
    loop {
        match manual.recv()? {
            ManualRuntimeInput::Message(message) => match message {
                HarnessOutputMessage::Configure(configure) => {
                    manual.dispatch_one(HarnessOutputMessage::Configure(configure.clone()))?;
                    return Ok(Some(configure));
                }
                HarnessOutputMessage::Disconnect(_) => return Ok(None),
                _ => {}
            },
            ManualRuntimeInput::InputClosed => return Ok(None),
            ManualRuntimeInput::Timeout => {}
        }
    }
}

fn load_runtime(
    configure: &Configure,
    output: Output,
    runtime_sender: RuntimeInputSender,
) -> Result<(ScriptRuntime, InitOutput, serde_json::Value), String> {
    let cfg = parse_config::<ExtConfig>(&configure.config)?;
    let script = cfg
        .script
        .ok_or_else(|| "rhai script config field is required".to_owned())?;
    let source = fs::read_to_string(&script)
        .map_err(|e| format!("reading Rhai script {}: {e}", script.display()))?;

    let mut engine = Engine::new();
    let host_state = Rc::new(RefCell::new(HostState::default()));
    register_host_functions(&mut engine, output, runtime_sender, host_state.clone());
    let max_expr_depth = cfg.limits.max_expr_depth.unwrap_or(64);
    engine.set_max_expr_depths(max_expr_depth, max_expr_depth);
    if let Some(max) = cfg.limits.max_operations {
        engine.set_max_operations(max);
    }
    if let Some(max) = cfg.limits.max_call_levels {
        engine.set_max_call_levels(max);
    }
    let ast = engine
        .compile(&source)
        .map_err(|e| format!("compiling Rhai script {}: {e}", script.display()))?;
    let mut runtime = ScriptRuntime {
        engine,
        ast,
        scope: Scope::new(),
        host_state,
        tools: HashMap::new(),
        wire_to_local_tools: HashMap::new(),
    };
    let config_json = init_config_json(&cfg.vars, configure.state_dir.as_ref());
    let init = runtime.init(config_json.clone())?;
    runtime.finish_tool_registration()?;
    Ok((runtime, init, config_json))
}

fn init_config_json(vars: &serde_json::Value, state_dir: Option<&PathBuf>) -> serde_json::Value {
    serde_json::json!({
        "vars": vars,
        "state_dir": state_dir.map(|p| p.display().to_string()),
    })
}

/// Decode harness-provided configuration CBOR into a typed config shape.
///
/// The error text preserves the human-readable serde diagnostic used in
/// `ConfigError` output, matching the former startup-helper parse behavior
/// without keeping that helper crate as a dependency.
fn parse_config<C: DeserializeOwned>(value: &CborValue) -> Result<C, String> {
    value.deserialized().map_err(|e| match e {
        path_ciborium_value::Error::Custom(message) => message,
    })
}

/// Fully scope-validated startup output ready for ordered emission.
struct PreparedInitMessages {
    /// Script-authored subscriptions, intercepts, and Ready text.
    init: InitOutput,
    /// Tool declarations after immutable prefix composition.
    tool_declarations: Vec<ToolRegistrationDeclared>,
}

/// Scope-compose every tool before emitting any init-derived declaration.
///
/// This preflight keeps a late composition failure from leaking an earlier
/// Subscribe, Intercept, ToolRegistrationDeclared, or Ready frame.
fn prepare_init_messages(
    manual: &mut ManualExtensionRuntime<()>,
    runtime: &mut ScriptRuntime,
    init: InitOutput,
) -> tau_client::ClientResult<PreparedInitMessages> {
    let handle = manual.handle();
    let scope = handle.tool_name_scope()?;
    let mut tool_declarations = Vec::new();
    let mut names = Vec::new();
    for registration in runtime.tool_registration_declarations() {
        let local_name = registration.tool.name.clone();
        let registration = scope.scope_registration(registration)?;
        names.push((registration.tool.name.clone(), local_name));
        tool_declarations.push(registration);
    }
    runtime.wire_to_local_tools.extend(names);
    Ok(PreparedInitMessages {
        init,
        tool_declarations,
    })
}

fn send_init_messages(
    manual: &mut ManualExtensionRuntime<()>,
    prepared: PreparedInitMessages,
) -> Result<(), Box<dyn Error>> {
    let PreparedInitMessages {
        init,
        tool_declarations,
    } = prepared;
    if !init.subscribe.is_empty() {
        manual.startup_subscribe(init.subscribe)?;
    }
    for intercept in init.intercept {
        manual.startup_intercept(intercept.selectors, intercept.priority)?;
    }
    for registration in tool_declarations {
        manual.startup_transient_event(Event::ToolRegistrationDeclared(registration))?;
    }
    manual.startup_ready(Some(
        init.ready_message
            .unwrap_or_else(|| "rhai ready".to_owned()),
    ))?;
    Ok(())
}

fn normalize_init_output(mut init: InitOutput) -> Result<InitOutput, String> {
    let Some(first) = init.intercept.first() else {
        return Ok(init);
    };
    let priority = first.priority;
    let mut selectors = Vec::new();
    for intercept in std::mem::take(&mut init.intercept) {
        if intercept.priority != priority {
            return Err("init intercept entries must all use the same priority".to_owned());
        }
        selectors.extend(intercept.selectors);
    }
    init.intercept = vec![InitIntercept {
        selectors,
        priority,
    }];
    Ok(init)
}
fn send_config_error(
    manual: &mut ManualExtensionRuntime<()>,
    message: String,
) -> Result<(), Box<dyn Error>> {
    manual.handle().config_error(message)?;
    Ok(())
}

fn register_host_functions(
    engine: &mut Engine,
    output: Output,
    runtime_sender: RuntimeInputSender,
    host_state: HostStateRef,
) {
    engine.register_type_with_name::<ShellJob>("ShellJob");

    let register_state = host_state.clone();
    engine.register_fn(
        "register_tool_group",
        move |name: ImmutableString, spec: Map| -> Result<(), Box<EvalAltResult>> {
            stage_tool_group(&register_state, name.as_str(), spec).map_err(eval_error)
        },
    );

    let register_state = host_state.clone();
    engine.register_fn(
        "register_tool",
        move |name: ImmutableString, spec: Map, handler: FnPtr| -> Result<(), Box<EvalAltResult>> {
            stage_tool(&register_state, name.as_str(), spec, handler).map_err(eval_error)
        },
    );

    let emit_output = output.clone();
    let emit_state = host_state.clone();
    engine.register_fn(
        "tau_emit",
        move |event: Dynamic| -> Result<(), Box<EvalAltResult>> {
            ensure_not_init(&emit_state, "tau_emit")?;
            enqueue_event(&emit_output, event, true);
            Ok(())
        },
    );

    let emit_output = output.clone();
    let emit_state = host_state.clone();
    engine.register_fn(
        "tau_emit_transient",
        move |event: Dynamic| -> Result<(), Box<EvalAltResult>> {
            ensure_not_init(&emit_state, "tau_emit_transient")?;
            enqueue_event(&emit_output, event, false);
            Ok(())
        },
    );

    let info_output = output.clone();
    let info_state = host_state.clone();
    engine.register_fn(
        "tau_info",
        move |message: ImmutableString| -> Result<(), Box<EvalAltResult>> {
            ensure_not_init(&info_state, "tau_info")?;
            info_output.request_notice(message.as_str(), NoticeLevel::Info);
            Ok(())
        },
    );

    let info_output = output.clone();
    let info_state = host_state.clone();
    engine.register_fn(
        "tau_info",
        move |message: ImmutableString, level: ImmutableString| -> Result<(), Box<EvalAltResult>> {
            ensure_not_init(&info_state, "tau_info")?;
            info_output.request_notice(message.as_str(), parse_info_level(level.as_str()));
            Ok(())
        },
    );

    let shell_state = host_state.clone();
    let shell_runtime_sender = runtime_sender.clone();
    engine.register_fn(
        "shell_spawn",
        move |command: ImmutableString, opts: Map| -> Result<ShellJob, Box<EvalAltResult>> {
            ensure_not_init(&shell_state, "shell_spawn")?;
            shell_spawn(
                &shell_state,
                &shell_runtime_sender,
                command.to_string(),
                opts,
            )
            .map_err(eval_error)
        },
    );

    let shell_state = host_state.clone();
    let shell_runtime_sender = runtime_sender;
    engine.register_fn(
        "shell_spawn",
        move |command: ImmutableString| -> Result<ShellJob, Box<EvalAltResult>> {
            ensure_not_init(&shell_state, "shell_spawn")?;
            shell_spawn(
                &shell_state,
                &shell_runtime_sender,
                command.to_string(),
                Map::new(),
            )
            .map_err(eval_error)
        },
    );

    engine.register_fn(
        "tau_log",
        move |level: ImmutableString, message: ImmutableString| {
            log_script_message(&level, &message)
        },
    );
}

/// Emit explicitly opted-in script-authored text on its private debug target.
fn log_script_message(level: &str, message: &str) {
    tracing::debug!(
        target: "rhai-script-private",
        requested_level = level,
        message,
        "rhai script log"
    );
}

fn eval_error(message: String) -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorRuntime(
        Dynamic::from(message),
        rhai::Position::NONE,
    ))
}

fn ensure_not_init(state: &HostStateRef, function_name: &str) -> Result<(), Box<EvalAltResult>> {
    if state.borrow().init_active {
        return Err(eval_error(format!(
            "{function_name} is not available during init"
        )));
    }
    Ok(())
}

fn stage_tool_group(state: &HostStateRef, name: &str, spec: Map) -> Result<(), String> {
    if !spec.is_empty() {
        return Err("register_tool_group spec must be empty in this version".to_owned());
    }
    let group_name = ToolGroupName::try_new(name.to_owned())
        .ok_or_else(|| format!("invalid tool group name `{name}`"))?;
    let mut state = state.borrow_mut();
    if !state.init_active {
        return Err("register_tool_group is only available during init".to_owned());
    }
    state.groups.insert(
        group_name.clone(),
        StagedToolGroup {
            name: group_name,
            prompt_fragment: None,
        },
    );
    Ok(())
}

fn stage_tool(state: &HostStateRef, name: &str, spec: Map, handler: FnPtr) -> Result<(), String> {
    let tool_name =
        ToolName::try_new(name.to_owned()).ok_or_else(|| format!("invalid tool name `{name}`"))?;
    let description = optional_string_field(&spec, "description")?;
    let model_visible_name = optional_string_field(&spec, "model_visible_name")?
        .map(|name| {
            ToolName::try_new(name.clone())
                .ok_or_else(|| format!("invalid model_visible_name `{name}`"))
        })
        .transpose()?;
    let enabled_by_default = optional_bool_field(&spec, "enabled_by_default")?.unwrap_or(true);
    let parameters = match spec.get("parameters") {
        Some(value) => Some(dynamic_to_json(value)?),
        None => None,
    };
    let group = optional_string_field(&spec, "group")?
        .map(|name| {
            ToolGroupName::try_new(name.clone())
                .ok_or_else(|| format!("invalid tool group name `{name}`"))
        })
        .transpose()?;
    let mut state = state.borrow_mut();
    if !state.init_active {
        return Err("register_tool is only available during init".to_owned());
    }
    state.tools.push(StagedTool {
        spec: ToolSpec {
            provider_scope: None,
            name: tool_name,
            model_visible_name,
            description,
            tool_type: ToolType::Function,
            parameters,
            format: None,
            // Rhai's registration API has no validated tag surface yet; see
            // `ARCH-tau-ext-rhai`.
            tags: Vec::new(),
            enabled_by_default,
            background_support: None,
            examples: Vec::new(),
        },
        group,
        handler,
    });
    Ok(())
}

fn optional_string_field(map: &Map, key: &str) -> Result<Option<String>, String> {
    map.get(key)
        .map(|value| {
            value
                .clone()
                .try_cast::<ImmutableString>()
                .map(|s| s.to_string())
                .ok_or_else(|| format!("field `{key}` must be a string"))
        })
        .transpose()
}

fn optional_bool_field(map: &Map, key: &str) -> Result<Option<bool>, String> {
    map.get(key)
        .map(|value| {
            value
                .clone()
                .try_cast::<bool>()
                .ok_or_else(|| format!("field `{key}` must be a bool"))
        })
        .transpose()
}

fn shell_spawn(
    state: &HostStateRef,
    runtime_sender: &RuntimeInputSender,
    command: String,
    opts: Map,
) -> Result<ShellJob, String> {
    let timeout_secs = optional_int_field(&opts, "timeout")?.unwrap_or(120);
    if timeout_secs < 0 {
        return Err("shell_spawn timeout must be non-negative".to_owned());
    }
    if MAX_SHELL_TIMEOUT_SECS < timeout_secs {
        return Err(format!(
            "shell_spawn timeout must be at most {MAX_SHELL_TIMEOUT_SECS} seconds"
        ));
    }
    let cwd = optional_string_field(&opts, "cwd")?.map(PathBuf::from);
    let on_complete = opts
        .get("on_complete")
        .map(|value| {
            value
                .clone()
                .try_cast::<FnPtr>()
                .ok_or_else(|| "shell_spawn on_complete must be a function pointer".to_owned())
        })
        .transpose()?;
    let tag = opts.get("tag").cloned();

    let mut state_guard = state.borrow_mut();
    if MAX_PENDING_SHELL_JOBS <= state_guard.shell_jobs.len() {
        return Err(format!(
            "too many pending shell jobs (limit {MAX_PENDING_SHELL_JOBS})"
        ));
    }
    let id = state_guard.allocate_shell_job_id()?;
    let cancel = shell::ShellCancel::default();
    let worker_cancel = cancel.clone();
    let sender = runtime_sender.clone();
    let worker_command = command.clone();
    let join_finished = ShellWorkerJoin::default();
    let worker_join_finished = join_finished.clone();
    let join_handle = std::thread::spawn(move || {
        let result = shell::run_shell_command(
            worker_command,
            cwd,
            Duration::from_secs(timeout_secs as u64),
            worker_cancel,
        );
        sender.send(RuntimeInput::ShellComplete(ShellCompletion {
            job_id: id,
            result,
        }));
        worker_join_finished.mark_finished();
    });
    state_guard.shell_jobs.insert(
        id,
        PendingShellJob {
            command,
            on_complete,
            tool_call: None,
            tool_claimed: false,
            tag,
            cancel,
            join_handle,
            join_finished,
        },
    );
    Ok(ShellJob { id })
}

fn optional_int_field(map: &Map, key: &str) -> Result<Option<i64>, String> {
    map.get(key)
        .map(|value| {
            value
                .clone()
                .try_cast::<rhai::INT>()
                .ok_or_else(|| format!("field `{key}` must be an integer"))
        })
        .transpose()
}

fn enqueue_event(output: &Output, event: Dynamic, persist: bool) {
    match dynamic_to_json(&event)
        .and_then(|value| serde_json::from_value::<Event>(value).map_err(|e| e.to_string()))
    {
        Ok(event) => {
            output.emit(event, persist);
        }
        Err(message) => {
            tracing::warn!(target: LOG_TARGET, "script emitted invalid event");
            output.request_notice(
                format!("rhai invalid event: {message}"),
                NoticeLevel::Warning,
            );
        }
    }
}

fn parse_info_level(level: &str) -> NoticeLevel {
    match level {
        "critical" | "warning" | "important" => NoticeLevel::Warning,
        "debug" => NoticeLevel::Debug,
        "trace" => NoticeLevel::Trace,
        _ => NoticeLevel::Info,
    }
}

impl ScriptRuntime {
    fn init(&mut self, config: serde_json::Value) -> Result<InitOutput, String> {
        if !self.has_function("init", 1) {
            return Ok(InitOutput::default());
        }
        self.host_state.borrow_mut().init_active = true;
        let result = match self.engine.call_fn::<Dynamic>(
            &mut self.scope,
            &self.ast,
            "init",
            (json_to_dynamic(&config)?,),
        ) {
            Ok(value) if value.is_unit() => Ok(InitOutput::default()),
            Ok(value) => dynamic_to_json(&value)
                .and_then(|value| serde_json::from_value(value).map_err(|e| e.to_string()))
                .and_then(normalize_init_output),
            Err(err) => Err(format!("running init: {err}")),
        };
        self.host_state.borrow_mut().init_active = false;
        result
    }

    fn finish_tool_registration(&mut self) -> Result<(), String> {
        let state = self.host_state.borrow();
        for tool in &state.tools {
            if !self.has_function(tool.handler.fn_name(), 2) {
                return Err(format!(
                    "tool handler `{}` must name a function with 2 parameters",
                    tool.handler.fn_name()
                ));
            }
        }
        self.tools = state
            .tools
            .iter()
            .map(|tool| (tool.spec.name.clone(), tool.handler.clone()))
            .collect();
        Ok(())
    }

    fn tool_registration_declarations(&self) -> Vec<ToolRegistrationDeclared> {
        let state = self.host_state.borrow();
        state
            .tools
            .iter()
            .map(|tool| ToolRegistrationDeclared {
                tool: tool.spec.clone(),
                tool_group: tool.group.as_ref().map(|group_name| {
                    state
                        .groups
                        .get(group_name)
                        .map(|group| ToolGroup {
                            name: group.name.clone(),
                            prompt_fragment: group.prompt_fragment.clone(),
                        })
                        .unwrap_or_else(|| ToolGroup {
                            name: group_name.clone(),
                            prompt_fragment: None,
                        })
                }),
                prompt_fragment: None,
            })
            .collect()
    }

    fn start(&mut self, config: serde_json::Value, output: &Output) {
        if self.has_function("start", 1) {
            let config = match json_to_dynamic(&config) {
                Ok(config) => config,
                Err(message) => {
                    report_callback_error(output, format!("preparing start config: {message}"));
                    return;
                }
            };
            match self
                .engine
                .call_fn::<Dynamic>(&mut self.scope, &self.ast, "start", (config,))
            {
                Ok(_) => {}
                Err(err) => report_callback_error(output, format!("rhai start failed: {err}")),
            }
            return;
        }

        if !self.has_function("start", 0) {
            return;
        }
        match self
            .engine
            .call_fn::<Dynamic>(&mut self.scope, &self.ast, "start", ())
        {
            Ok(_) => {}
            Err(err) => report_callback_error(output, format!("rhai start failed: {err}")),
        }
    }

    fn on_delivered_event(
        &mut self,
        event: Event,
        replay: bool,
        recorded_at: Option<UnixMicros>,
        output: &Output,
    ) -> ClientResult {
        // ToolStarted currently carries no provider/extension identity; the
        // harness-routed globally visible tool name is the only ownership
        // signal available to extensions, so Rhai dispatch is necessarily
        // name-based until the protocol grows an owner field.
        if let Event::ToolStarted(started) = &event
            && let Some(local_tool_name) = self.wire_to_local_tools.get(&started.tool_name)
        {
            if !replay {
                self.on_tool_started(started.clone(), local_tool_name.clone(), output)?;
            }
            return Ok(());
        }
        let event = match serde_json::to_value(event)
            .map_err(|e| e.to_string())
            .and_then(|v| json_to_dynamic(&v))
        {
            Ok(event) => event,
            Err(message) => {
                report_callback_error(output, format!("preparing on_event: {message}"));
                return Ok(());
            }
        };
        let meta = match json_to_dynamic(&meta_json(replay, recorded_at)) {
            Ok(meta) => meta,
            Err(message) => {
                report_callback_error(output, format!("preparing on_event metadata: {message}"));
                return Ok(());
            }
        };
        if !self.has_function("on_event", 2) {
            return Ok(());
        }
        match self
            .engine
            .call_fn::<Dynamic>(&mut self.scope, &self.ast, "on_event", (event, meta))
        {
            Ok(_) => {}
            Err(err) => report_callback_error(output, format!("rhai on_event failed: {err}")),
        }
        Ok(())
    }

    fn on_intercept(&mut self, event: Event, persist: bool, output: &Output) -> InterceptAction {
        let event = match serde_json::to_value(event)
            .map_err(|e| e.to_string())
            .and_then(|v| json_to_dynamic(&v))
        {
            Ok(event) => event,
            Err(message) => {
                report_callback_error(output, format!("preparing on_intercept: {message}"));
                return InterceptAction::Pass(None);
            }
        };
        if !self.has_function("on_intercept", 2) {
            return InterceptAction::Pass(None);
        }
        match self.engine.call_fn::<Dynamic>(
            &mut self.scope,
            &self.ast,
            "on_intercept",
            (event, persist),
        ) {
            Ok(value) => parse_intercept_action(value).unwrap_or_else(|message| {
                report_callback_error(output, format!("invalid on_intercept result: {message}"));
                InterceptAction::Pass(None)
            }),
            Err(err) => {
                report_callback_error(output, format!("rhai on_intercept failed: {err}"));
                InterceptAction::Pass(None)
            }
        }
    }

    fn on_tool_started(
        &mut self,
        started: ToolStarted,
        local_tool_name: ToolName,
        output: &Output,
    ) -> ClientResult {
        let Some(handler) = self.tools.get(&local_tool_name).cloned() else {
            return Ok(());
        };
        let mut local_started = started.clone();
        local_started.tool_name = local_tool_name;
        let args = match cbor_to_json(&started.arguments).and_then(|json| json_to_dynamic(&json)) {
            Ok(args) => args,
            Err(message) => {
                self.emit_tool_error(
                    &started,
                    format!("preparing tool arguments: {message}"),
                    output,
                )?;
                return Ok(());
            }
        };
        let call = match json_to_dynamic(&tool_call_json(&local_started)) {
            Ok(call) => call,
            Err(message) => {
                self.emit_tool_error(
                    &started,
                    format!("preparing tool call metadata: {message}"),
                    output,
                )?;
                return Ok(());
            }
        };
        match handler.call::<Dynamic>(&self.engine, &self.ast, (args, call)) {
            Ok(value) => self.handle_tool_value(value, started, output)?,
            Err(err) => {
                self.emit_tool_error(&started, format!("rhai tool handler failed: {err}"), output)?
            }
        }
        Ok(())
    }

    fn handle_tool_value(
        &mut self,
        value: Dynamic,
        started: ToolStarted,
        output: &Output,
    ) -> ClientResult {
        if let Some(job) = value.clone().try_cast::<ShellJob>() {
            let mut state = self.host_state.borrow_mut();
            if let Some(pending) = state.shell_jobs.get_mut(&job.id) {
                if pending.tool_claimed {
                    drop(state);
                    self.emit_tool_error(
                        &started,
                        format!("shell job {} was already returned by a tool call", job.id),
                        output,
                    )?;
                    return Ok(());
                }
                pending.tool_claimed = true;
                pending.tool_call = Some(PendingToolCall {
                    call_id: started.call_id,
                    tool_name: started.tool_name,
                    tool_type: ToolType::Function,
                    originator: started.originator,
                });
                return Ok(());
            }
            drop(state);
            self.emit_tool_error(&started, format!("unknown shell job {}", job.id), output)?;
            return Ok(());
        }
        match dynamic_to_json(&value) {
            Ok(json) => self.emit_tool_result(&started, tau_proto::json_to_cbor(&json), output)?,
            Err(message) => {
                self.emit_tool_error(&started, format!("invalid tool result: {message}"), output)?
            }
        }
        Ok(())
    }

    fn on_shell_complete(&mut self, completion: ShellCompletion, output: &Output) -> ClientResult {
        let Some(job) = self
            .host_state
            .borrow_mut()
            .shell_jobs
            .remove(&completion.job_id)
        else {
            return Ok(());
        };
        let result_dynamic = match json_to_dynamic(&completion.result.value) {
            Ok(value) => value,
            Err(message) => {
                if let Some(call) = &job.tool_call {
                    emit_pending_tool_error(
                        output,
                        call,
                        format!("preparing shell result: {message}"),
                    )?;
                }
                return Ok(());
            }
        };
        let job_dynamic = match json_to_dynamic(&shell_job_json(completion.job_id, &job)) {
            Ok(value) => value,
            Err(message) => {
                if let Some(call) = &job.tool_call {
                    emit_pending_tool_error(
                        output,
                        call,
                        format!("preparing shell job: {message}"),
                    )?;
                }
                return Ok(());
            }
        };
        let had_callback = job.on_complete.is_some();
        let outcome = if let Some(callback) = job.on_complete {
            callback.call::<Dynamic>(&self.engine, &self.ast, (result_dynamic, job_dynamic))
        } else {
            Ok(Dynamic::UNIT)
        };
        match (outcome, job.tool_call) {
            (Ok(value), Some(call)) if value.clone().try_cast::<ShellJob>().is_some() => {
                let chained = value.cast::<ShellJob>();
                if let Some(pending) = self.host_state.borrow_mut().shell_jobs.get_mut(&chained.id)
                {
                    if pending.tool_claimed {
                        emit_pending_tool_error(
                            output,
                            &call,
                            format!(
                                "chained shell job {} was already returned by a tool call",
                                chained.id
                            ),
                        )?;
                    } else {
                        pending.tool_claimed = true;
                        pending.tool_call = Some(call);
                    }
                } else {
                    emit_pending_tool_error(
                        output,
                        &call,
                        format!("unknown chained shell job {}", chained.id),
                    )?;
                }
            }
            (Ok(value), Some(call)) => {
                let result = if value.is_unit() && !had_callback {
                    completion
                        .result
                        .output
                        .into_cbor()
                        .expect("valid shell presentation")
                } else {
                    match dynamic_to_json(&value) {
                        Ok(json) => tau_proto::json_to_cbor(&json),
                        Err(message) => {
                            emit_pending_tool_error(
                                output,
                                &call,
                                format!("invalid shell callback result: {message}"),
                            )?;
                            return Ok(());
                        }
                    }
                };
                emit_pending_tool_result(output, &call, result)?;
            }
            (Ok(_), None) => {}
            (Err(err), Some(call)) => emit_pending_tool_error(
                output,
                &call,
                format!("rhai shell callback failed: {err}"),
            )?,
            (Err(err), None) => {
                report_callback_error(output, format!("rhai shell callback failed: {err}"))
            }
        }
        Ok(())
    }

    fn emit_tool_result(
        &self,
        started: &ToolStarted,
        result: CborValue,
        output: &Output,
    ) -> ClientResult {
        let call = pending_call_from_started(started);
        emit_pending_tool_result(output, &call, result)
    }

    fn emit_tool_error(
        &self,
        started: &ToolStarted,
        message: String,
        output: &Output,
    ) -> ClientResult {
        let call = pending_call_from_started(started);
        emit_pending_tool_error(output, &call, message)
    }

    fn has_function(&self, name: &str, params: usize) -> bool {
        self.ast
            .iter_functions()
            .any(|f| f.name == name && f.params.len() == params)
    }

    fn has_pending_shell_jobs(&self) -> bool {
        !self.host_state.borrow().shell_jobs.is_empty()
    }

    fn cancel_and_join_pending_shell_jobs(&self) {
        let jobs: Vec<_> = self
            .host_state
            .borrow_mut()
            .shell_jobs
            .drain()
            .map(|(_, job)| job)
            .collect();
        for job in &jobs {
            job.cancel.cancel();
        }
        for job in jobs {
            join_shell_worker_bounded(job);
        }
    }
}

impl Drop for ScriptRuntime {
    fn drop(&mut self) {
        self.cancel_and_join_pending_shell_jobs();
    }
}

fn join_shell_worker_bounded(job: PendingShellJob) {
    job.cancel.cancel();
    if job.join_finished.wait_timeout(SHELL_SHUTDOWN_JOIN_TIMEOUT) {
        if job.join_handle.join().is_err() {
            tracing::warn!(target: LOG_TARGET, "shell worker panicked during shutdown");
        }
    } else {
        tracing::warn!(
            target: LOG_TARGET,
            "shell worker did not finish within shutdown timeout after cancellation"
        );
    }
}

fn report_callback_error(output: &Output, message: String) {
    tracing::warn!(target: LOG_TARGET, "rhai callback failed");
    output.request_notice(message, NoticeLevel::Warning);
}

fn meta_json(replay: bool, recorded_at: Option<UnixMicros>) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert("replay".to_owned(), serde_json::Value::Bool(replay));
    if let Some(recorded_at) = recorded_at {
        map.insert("recorded_at".to_owned(), u64_meta_value(recorded_at.get()));
    }
    serde_json::Value::Object(map)
}

fn u64_meta_value(value: u64) -> serde_json::Value {
    if let Ok(value) = i64::try_from(value) {
        serde_json::Value::Number(value.into())
    } else {
        serde_json::Value::String(value.to_string())
    }
}

fn pending_call_from_started(started: &ToolStarted) -> PendingToolCall {
    PendingToolCall {
        call_id: started.call_id.clone(),
        tool_name: started.tool_name.clone(),
        tool_type: ToolType::Function,
        originator: started.originator.clone(),
    }
}

fn emit_pending_tool_result(
    output: &Output,
    call: &PendingToolCall,
    result: CborValue,
) -> ClientResult {
    output.report_tool_result(ToolResult {
        captured_output: None,
        presentation: Default::default(),
        call_id: call.call_id.clone(),
        tool_name: call.tool_name.clone(),
        tool_type: call.tool_type,
        result,
        provider_content: Vec::new(),
        kind: ToolResultKind::Final,
        display: None,
        originator: call.originator.clone(),
    })
}

fn emit_pending_tool_error(
    output: &Output,
    call: &PendingToolCall,
    message: String,
) -> ClientResult {
    output.report_tool_error(ToolError {
        captured_output: None,
        presentation: Default::default(),
        call_id: call.call_id.clone(),
        tool_name: call.tool_name.clone(),
        tool_type: call.tool_type,
        message: "rhai-tool-failed".to_owned(),
        details: Some(
            tau_proto::ToolOutput::new()
                .body(message)
                .into_cbor()
                .expect("valid Rhai diagnostic"),
        ),
        display: None,
        originator: call.originator.clone(),
    })
}

fn tool_call_json(started: &ToolStarted) -> serde_json::Value {
    serde_json::json!({
        "call_id": started.call_id.as_str(),
        "tool_name": started.tool_name.as_str(),
        "agent_id": started.agent_id.as_str(),
        "originator": started.originator,
        "tool_type": ToolType::Function,
    })
}

fn shell_job_json(id: ShellJobId, job: &PendingShellJob) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    map.insert(
        "id".to_owned(),
        serde_json::Value::Number(id.as_rhai_int().into()),
    );
    map.insert(
        "command".to_owned(),
        serde_json::Value::String(job.command.clone()),
    );
    if let Some(tag) = &job.tag
        && let Ok(tag) = dynamic_to_json(tag)
    {
        map.insert("tag".to_owned(), tag);
    }
    serde_json::Value::Object(map)
}

fn cbor_to_json(value: &CborValue) -> Result<serde_json::Value, String> {
    match value {
        CborValue::Null => Ok(serde_json::Value::Null),
        CborValue::Bool(v) => Ok(serde_json::Value::Bool(*v)),
        CborValue::Integer(v) => i64::try_from(*v)
            .map(|v| serde_json::Value::Number(v.into()))
            .map_err(|_| "CBOR integer is outside JSON integer range".to_owned()),
        CborValue::Float(v) => serde_json::Number::from_f64(*v)
            .map(serde_json::Value::Number)
            .ok_or_else(|| "CBOR float must be finite".to_owned()),
        CborValue::Text(v) => Ok(serde_json::Value::String(v.clone())),
        CborValue::Bytes(_) => Err("CBOR bytes are not JSON-compatible".to_owned()),
        CborValue::Array(values) => values
            .iter()
            .map(cbor_to_json)
            .collect::<Result<Vec<_>, _>>()
            .map(serde_json::Value::Array),
        CborValue::Map(entries) => {
            let mut map = serde_json::Map::new();
            for (key, value) in entries {
                let CborValue::Text(key) = key else {
                    return Err("CBOR map key is not a string".to_owned());
                };
                map.insert(key.clone(), cbor_to_json(value)?);
            }
            Ok(serde_json::Value::Object(map))
        }
        CborValue::Tag(_, inner) => cbor_to_json(inner),
        _ => Err("unsupported CBOR value".to_owned()),
    }
}
fn parse_intercept_action(value: Dynamic) -> Result<InterceptAction, String> {
    if value.is_unit() {
        return Ok(InterceptAction::Pass(None));
    }
    if let Some(s) = value.clone().try_cast::<ImmutableString>() {
        return match s.as_str() {
            "pass" => Ok(InterceptAction::Pass(None)),
            "drop" => Ok(InterceptAction::Drop),
            other => Err(format!("unknown action string `{other}`")),
        };
    }
    let json = dynamic_to_json(&value)?;
    let obj = json
        .as_object()
        .ok_or_else(|| "result must be (), string, or map".to_owned())?;
    let kind = obj
        .get("kind")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "result map needs string `kind`".to_owned())?;
    match kind {
        "pass" => {
            let event = obj
                .get("event")
                .cloned()
                .map(serde_json::from_value::<Event>)
                .transpose()
                .map_err(|e| e.to_string())?;
            Ok(InterceptAction::Pass(event.map(Box::new)))
        }
        "drop" => Ok(InterceptAction::Drop),
        other => Err(format!("unknown action kind `{other}`")),
    }
}

fn json_to_dynamic(value: &serde_json::Value) -> Result<Dynamic, String> {
    match value {
        serde_json::Value::Null => Ok(Dynamic::UNIT),
        serde_json::Value::Bool(v) => Ok(Dynamic::from_bool(*v)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Dynamic::from_int(i as rhai::INT))
            } else if let Some(u) = n.as_u64() {
                if let Ok(i) = rhai::INT::try_from(u) {
                    Ok(Dynamic::from_int(i))
                } else {
                    Ok(Dynamic::from(u.to_string()))
                }
            } else if let Some(f) = n.as_f64() {
                Ok(Dynamic::from_float(f as rhai::FLOAT))
            } else {
                Err("unsupported JSON number".to_owned())
            }
        }
        serde_json::Value::String(v) => Ok(Dynamic::from(v.clone())),
        serde_json::Value::Array(values) => values
            .iter()
            .map(json_to_dynamic)
            .collect::<Result<Array, _>>()
            .map(Dynamic::from_array),
        serde_json::Value::Object(values) => {
            let mut map = Map::new();
            for (key, value) in values {
                map.insert(key.as_str().into(), json_to_dynamic(value)?);
            }
            Ok(Dynamic::from_map(map))
        }
    }
}

fn dynamic_to_json(value: &Dynamic) -> Result<serde_json::Value, String> {
    if value.is_unit() {
        return Ok(serde_json::Value::Null);
    }
    if let Some(v) = value.clone().try_cast::<bool>() {
        return Ok(serde_json::Value::Bool(v));
    }
    if let Some(v) = value.clone().try_cast::<rhai::INT>() {
        return Ok(serde_json::Value::Number(v.into()));
    }
    if let Some(v) = value.clone().try_cast::<rhai::FLOAT>() {
        return serde_json::Number::from_f64(v)
            .map(serde_json::Value::Number)
            .ok_or_else(|| "float must be finite".to_owned());
    }
    if let Some(v) = value.clone().try_cast::<ImmutableString>() {
        return Ok(serde_json::Value::String(v.to_string()));
    }
    if let Some(values) = value.clone().try_cast::<Array>() {
        return values
            .iter()
            .map(dynamic_to_json)
            .collect::<Result<Vec<_>, _>>()
            .map(serde_json::Value::Array);
    }
    if let Some(values) = value.clone().try_cast::<Map>() {
        let mut map = serde_json::Map::new();
        for (key, value) in values {
            map.insert(key.to_string(), dynamic_to_json(&value)?);
        }
        return Ok(serde_json::Value::Object(map));
    }
    Err(format!(
        "unsupported Rhai value type `{}`",
        value.type_name()
    ))
}
