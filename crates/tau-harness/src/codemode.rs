//! Agent-owned, live-only named VMs. One FIFO per VM, one active feed per
//! FIFO.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tau_config::settings::{Codemode, CodemodePolicy, CodemodeSelection, Interpreter};
use tau_proto::{CborValue, Event, ToolCallId, ToolName, ToolSpec, ToolType};

use crate::event::{HarnessCommand, HarnessEvent};
use crate::internal_tools::AgentOwnedInternalToolCall;
use crate::{AgentId, HarnessError, InternalToolHandler, InternalToolHost};

mod bridge;
mod events;
mod process;
mod projection;
#[cfg(all(test, feature = "codemode-integration-tests"))]
mod python_tests;
pub(crate) use bridge::{AdmitError, Callback, Intent};
pub(crate) use events::Admission;
pub(crate) use process::FinishText;

/// Private, exact invocation of the process-isolated Python interpreter.
pub const PYTHON_WORKER_ARG: &str = "__tau-codemode-python";
/// Private, exact invocation of the process-isolated Scheme interpreter.
pub const SCHEME_WORKER_ARG: &str = "__tau-codemode-scheme";

static WORKER_EXECUTABLE: OnceLock<fn() -> std::io::Result<PathBuf>> = OnceLock::new();

/// Declare once at startup that this executable implements both worker modes.
///
/// The harness only resolves the absolute executable path when policy enables
/// code mode. Embedders without the private entry points must not register.
pub fn register_codemode_workers(resolve: fn() -> std::io::Result<PathBuf>) {
    WORKER_EXECUTABLE
        .set(resolve)
        .expect("code mode already registered");
}

/// An exact command, including the interpreter selector for this VM.
#[derive(Clone)]
pub(crate) struct Worker {
    /// Absolute path, never a PATH lookup.
    pub(crate) executable: PathBuf,
    /// Private language-specific argument.
    pub(crate) argument: &'static str,
}

#[cfg(all(test, feature = "codemode-integration-tests"))]
pub(crate) fn test_executable() -> PathBuf {
    std::env::current_exe()
        .expect("test executable")
        .ancestors()
        .map(|dir| dir.join("tau"))
        .find(|p| p.is_file())
        .expect("build dpc-tau in the test profile")
}

pub(crate) const NAME: &str = "exec";

const MAX_NESTED_CALLS: usize = 1024;
const MAX_SESSION_VMS: usize = 512;
const SESSION_FULL: &str = "exec VM limit reached (512 per session); reuse an existing VM or ask the operator to unload an idle VM owner";
const MAX_AGENT_VMS: usize = 128;
const MAX_QUEUED: usize = 8;
const MIN_WAIT_ARGUMENT_SECONDS: u64 = 1;
const MIN_WAIT_SECONDS: u64 = 2;
const MAX_WAIT_SECONDS: u64 = 1440;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    /// Restricted source, bounded in bytes.
    code: String,
    /// Omitted names select the agent's main VM.
    vm_id: Option<String>,
    /// Optional quiet fallback for the outer invocation only.
    wait_seconds: Option<u64>,
    /// Explicit Python-only opt-in, independent of the VM name.
    #[serde(default, deserialize_with = "monitor_option")]
    monitor: Option<bool>,
}

/// A comment keeps the snippet valid source on the raw interface.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOptions {
    /// Optional interpreter name.
    vm_id: Option<String>,
    /// Same dispatch preference as the function interface.
    wait_seconds: Option<u64>,
    /// Explicit Python-only opt-in, independent of the VM name.
    #[serde(default, deserialize_with = "monitor_option")]
    monitor: Option<bool>,
}

// Absence is distinct from false (Scheme supports neither true nor false).
fn monitor_option<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    bool::deserialize(d).map(Some)
}

fn pragma(interpreter: Interpreter) -> &'static str {
    match interpreter {
        Interpreter::Python => "# tau:",
        Interpreter::Scheme => "; tau:",
    }
}

fn raw_options(source: &str, interpreter: Interpreter) -> Result<RawOptions, &'static str> {
    let Some(json) = source
        .lines()
        .next()
        .and_then(|line| line.strip_prefix(pragma(interpreter)))
    else {
        if source.starts_with("# tau:") || source.starts_with("; tau:") {
            return Err("wrong exec options prefix for this interpreter");
        }
        return Ok(RawOptions::default());
    };
    if !json.trim_start().starts_with('{') {
        return Err("expected tau: followed by a JSON object");
    }
    let options: RawOptions = serde_json::from_str(json).map_err(|_| match interpreter {
        Interpreter::Python => "invalid tau: options; expected vm_id, wait_seconds and/or monitor",
        Interpreter::Scheme => "invalid tau: options; expected vm_id and/or wait_seconds",
    })?;
    if interpreter == Interpreter::Scheme && options.monitor.is_some() {
        return Err("monitor requires Python");
    }
    Ok(options)
}

impl Arguments {
    fn parse(arguments: &CborValue, interpreter: Interpreter) -> Result<Self, &'static str> {
        if let CborValue::Text(code) = arguments {
            let options = raw_options(code, interpreter)?;
            return Ok(Self {
                code: code.clone(),
                vm_id: options.vm_id,
                wait_seconds: options.wait_seconds,
                monitor: options.monitor,
            });
        }
        arguments
            .deserialized()
            .map_err(|_| "invalid exec arguments")
    }
}

/// Freeze opt-in before dispatch. A later schema repair of an unrelated
/// field must not change how this call publishes output.
pub(crate) fn monitor_requested(arguments: &CborValue, selection: CodemodeSelection) -> bool {
    if selection.mode == Codemode::Disabled || selection.interpreter != Interpreter::Python {
        return false;
    }
    match arguments {
        CborValue::Text(source) => raw_options(source, selection.interpreter)
            .is_ok_and(|options| options.monitor == Some(true)),
        _ => tau_proto::cbor_bool_field(arguments, "monitor") == Some(true),
    }
}

/// Describe the invocation without duplicating the source in the journal.
pub(crate) fn invocation_display(
    item_index: u32,
    interpreter: Interpreter,
    arguments: &CborValue,
) -> tau_proto::FullToolCallDisplay {
    let (vm_id, text_argument) = match arguments {
        CborValue::Text(source) => (
            raw_options(source, interpreter)
                .ok()
                .and_then(|opts| opts.vm_id),
            None,
        ),
        _ => (
            arguments.as_map().and_then(|fields| {
                fields
                    .iter()
                    .find(|(key, _)| key.as_text() == Some("vm_id"))
                    .and_then(|(_, value)| value.as_text())
                    .filter(|name| !name.is_empty() && name.len() <= 64)
                    .map(str::to_owned)
            }),
            Some("code".to_owned()),
        ),
    };
    let label = vm_id
        .filter(|name| !name.is_empty() && name.len() <= 64)
        .unwrap_or_else(|| "main".into());
    tau_proto::FullToolCallDisplay {
        item_index,
        label,
        text_argument,
    }
}

/// Project prior raw rounds for a Function-only destination without changing
/// the stored source or executing it. Keep even malformed snippets visible.
pub(crate) fn project_function_history(context: &mut tau_proto::PromptContext) {
    use tau_proto::{ContextBlock, ContextItem};

    let mut raw = HashSet::new();
    for block in &mut context.blocks {
        let items = match block {
            ContextBlock::AssistantResponse(response) => &mut response.output_items,
            ContextBlock::UserInput(input) => &mut input.items,
            ContextBlock::ToolResults(results) => {
                for result in &mut results.items {
                    if raw.remove(&result.call_id) {
                        result.tool_type = ToolType::Function;
                    }
                }
                continue;
            }
        };
        for item in items {
            match item {
                ContextItem::ToolCall(call)
                    if call.name.as_str() == NAME && call.tool_type == ToolType::Custom =>
                {
                    let CborValue::Text(source) = &mut call.arguments else {
                        continue;
                    };
                    let interpreter = if source.starts_with(pragma(Interpreter::Scheme)) {
                        Interpreter::Scheme
                    } else {
                        Interpreter::Python
                    };
                    let options = raw_options(source, interpreter).unwrap_or_default();
                    let mut args = vec![(
                        CborValue::Text("code".into()),
                        CborValue::Text(std::mem::take(source)),
                    )];
                    if let Some(vm) = options.vm_id {
                        args.push((CborValue::Text("vm_id".into()), CborValue::Text(vm)));
                    }
                    if let Some(seconds) = options.wait_seconds {
                        args.push((
                            CborValue::Text("wait_seconds".into()),
                            CborValue::Integer(seconds.into()),
                        ));
                    }
                    if let Some(monitor) = options.monitor {
                        args.push((CborValue::Text("monitor".into()), CborValue::Bool(monitor)));
                    }
                    call.arguments = CborValue::Map(args);
                    call.raw_arguments_json = None;
                    call.responses_envelope = None;
                    call.tool_type = ToolType::Function;
                    raw.insert(call.call_id.clone());
                }
                ContextItem::ToolResult(result) if raw.remove(&result.call_id) => {
                    result.tool_type = ToolType::Function;
                }
                _ => {}
            }
        }
    }
}

/// Select the raw interface only on the effective, harness-owned declaration.
pub(crate) fn exec_spec(
    mut spec: ToolSpec,
    interpreter: Interpreter,
    raw: bool,
    scheme_grammar: bool,
) -> ToolSpec {
    if !raw {
        if interpreter == Interpreter::Scheme {
            if scheme_grammar && let Some(parameters) = &mut spec.parameters {
                parameters["properties"]["code"][tau_proto::SCHEME_EXEC_MARKER] = true.into();
            }
            spec.description = Some("Run restricted Scheme in a named VM (default main). Use the Scheme tool catalog in the system prompt.".into());
        } else if let Some(parameters) = &mut spec.parameters {
            parameters["properties"]["monitor"] = serde_json::json!({
                "type":"boolean",
                "description":"Enable notify(text) in this Python snippet. Text only, 8 KiB final output. Default false."
            });
        }
        return spec;
    }
    let prefix = pragma(interpreter);
    let options = match interpreter {
        Interpreter::Python => {
            "All fields are optional. Add \"monitor\":true to enable notify(text) for this snippet (text only, 8 KiB final output)."
        }
        Interpreter::Scheme => "Both fields are optional.",
    };
    spec.tool_type = ToolType::Custom;
    spec.parameters = None;
    // Adapt openai/codex's codex-rs/core/src/tools/code_mode/execute_spec.rs
    // to the exact first-line comment accepted by raw_options.
    spec.format = Some(tau_proto::ToolFormat::Grammar {
        syntax: tau_proto::ToolGrammarSyntax::Lark,
        definition: include_str!("codemode/exec.lark").replace("# tau:", prefix),
    });
    spec.description = Some(format!(
        r#"Send restricted {interpreter:?} source directly, without JSON or fences. Use the {interpreter:?} tool catalog in the system prompt. Optional first line: {prefix} {{"vm_id":"main","wait_seconds":120}}
{options} Quiet foreground wait: integer 1–1440 seconds from dispatch (default 15). A value of 1 uses the 2s minimum. Ready input after 2s or an earlier sibling deadline can background the round sooner. Expiry does not cancel work or join children."#
    ));
    spec
}

/// Read only the dispatch preference, leaving source in place.
pub(crate) fn quiet_wait(arguments: &CborValue, interpreter: Interpreter) -> Option<Duration> {
    let seconds = match arguments {
        CborValue::Text(source) => raw_options(source, interpreter).ok()?.wait_seconds?,
        _ => u64::try_from(tau_proto::cbor_int_field(arguments, "wait_seconds")?).ok()?,
    };
    normalize_wait_seconds(seconds)
}

fn normalize_wait_seconds(seconds: u64) -> Option<Duration> {
    (MIN_WAIT_ARGUMENT_SECONDS..=MAX_WAIT_SECONDS)
        .contains(&seconds)
        .then(|| Duration::from_secs(seconds.max(MIN_WAIT_SECONDS)))
}

/// Isolated VM identity within this live harness session.
type Key = (AgentId, Interpreter, String);

struct Job {
    /// Real model declaration, retained until completion.
    owner: AgentOwnedInternalToolCall,
    /// Validated program awaiting execution.
    code: String,
}

struct Vm {
    /// Transfer the supervisor's session charge after this incarnation exits.
    successor: SyncSender<Assignment>,
    /// Last completed snippet, for pressure-only eviction.
    last_used: Instant,
    /// Private sender; dropping it retires the worker off-loop.
    feed: SyncSender<String>,
    /// Unforgeable incarnation, also used to skip retired queued work.
    alive: Arc<AtomicBool>,
    /// VM-local capabilities and unread structured output.
    events: events::Events,
    /// Exact routed calls for which this VM owns a handle.
    calls: HashMap<ToolCallId, RoutedSource>,
    /// A synchronous private callback never allocates a Python handle.
    printing: Option<Printing>,
    images: Vec<tau_proto::ToolResultContentPart>,
    /// Currently submitted original declaration.
    active: Option<AgentOwnedInternalToolCall>,
    /// Cancellation belongs only to the active snippet.
    cancelled: bool,
    /// Submitted, not yet executed snippets.
    queue: VecDeque<Job>,
}

struct Printing {
    id: ToolCallId,
    reply: SyncSender<serde_json::Value>,
    verified: Option<tau_proto::ToolResultContentPart>,
}

/// Nested source delivery and terminal projection chosen at admission.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputMode {
    /// Semantic progress only.
    Ordinary,
    /// Single-shot success text includes the producer's semantic headers.
    RenderedText,
    /// Patch failures combine structured effects with diagnostic text.
    Patch,
    /// Ordered text updates with an ordinary machine result.
    Ordered,
    /// Ordered text updates with a structured process result.
    Shell,
}

#[derive(Clone, Copy)]
struct RoutedSource {
    /// VM-local target pinned by a handle-based cancel invocation.
    cancel_handle: Option<u64>,
    /// VM-local event handle.
    handle: u64,
    /// Frozen output policy for this invocation.
    output: OutputMode,
    /// The next sequence expected from this stream, and total accepted bytes.
    next_sequence: u64,
    stream_bytes: usize,
}

impl Drop for Vm {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}

pub(crate) struct Completed {
    /// Identity of the originating VM.
    key: Key,
    /// Distinguishes stale replies after teardown and re-creation.
    incarnation: Arc<AtomicBool>,
    /// A transport failure retires the entire worker without replay.
    outcome: Option<process::Outcome>,
}

enum ImplicitWaitNotice {
    Pending,
    Warned,
}

/// Central-loop-owned admission and FIFO state. Never persisted or replayed.
#[derive(Default)]
pub(crate) struct Runtime {
    /// Cancellation hides the result, so defer its advisory until the
    /// loaded agent receives another Scheme outcome.
    implicit_wait_notices: HashMap<AgentId, ImplicitWaitNotice>,
    /// Coalesce losses until the owner's next passive notice commits.
    resets: HashMap<AgentId, BTreeSet<(Interpreter, String)>>,
    /// Exercise real transfers without spawning hundreds of processes.
    #[cfg(test)]
    pub(crate) session_limit: Option<usize>,
    /// One reference per live supervisor, including a retiring agent’s threads.
    supervisors: Arc<()>,
    /// Weak references charge unloading supervisors to their original agent.
    agent_slots: HashMap<AgentId, std::sync::Weak<()>>,
    /// All currently admitted VMs, bounded across the session.
    vms: HashMap<Key, Vm>,
    /// Override the shared live call limit in deterministic routing fixtures.
    #[cfg(test)]
    nested_limit: Option<usize>,
    /// Built-in interpreters enabled at harness startup.
    pub(crate) workers: HashMap<Interpreter, Worker>,
}

impl Runtime {
    /// Check availability before admission: a missing worker must not evict a
    /// VM.
    pub(crate) fn new(policy: &CodemodePolicy) -> Self {
        Self::with_resolver(policy, WORKER_EXECUTABLE.get().copied())
    }

    fn with_resolver(
        policy: &CodemodePolicy,
        resolver: Option<fn() -> std::io::Result<PathBuf>>,
    ) -> Self {
        let mut runtime = Self::default();
        if policy.reserves_exec()
            && let Some(resolve) = resolver
            && let Ok(executable) = resolve()
            && executable.is_absolute()
        {
            runtime.install_workers(policy, &executable);
        }
        runtime
    }

    pub(crate) fn install_workers(
        &mut self,
        policy: &CodemodePolicy,
        executable: &std::path::Path,
    ) {
        for (language, argument) in [
            (Interpreter::Python, PYTHON_WORKER_ARG),
            (Interpreter::Scheme, SCHEME_WORKER_ARG),
        ] {
            if policy.uses_interpreter(language) {
                self.workers.insert(
                    language,
                    Worker {
                        executable: executable.to_owned(),
                        argument,
                    },
                );
            }
        }
    }

    /// Snapshot the active owner only while the target still awaits VM handoff.
    pub(crate) fn queued_behind(
        &self,
        cid: &AgentId,
        target: &ToolCallId,
    ) -> Option<(&ToolCallId, &str)> {
        let ((_, _, name), vm) = self.vms.iter().find(|((owner, ..), vm)| {
            owner == cid && vm.queue.iter().any(|job| &job.owner.call().id == target)
        })?;
        Some((&vm.active.as_ref()?.call().id, name))
    }

    /// Preserve unread results and active VM operations through idle
    /// retirement.
    pub(crate) fn has_vm_work(&self, cid: &AgentId) -> bool {
        self.vms
            .iter()
            .any(|((owner, ..), vm)| owner == cid && !vm.reclaimable())
    }

    /// Require the original VM and a quiescent owner, including unread results.
    pub(crate) fn ready_to_finish(&self, cid: &AgentId, source: &Arc<AtomicBool>) -> bool {
        let mut current = false;
        for ((owner, ..), vm) in &self.vms {
            if owner == cid {
                current |= Arc::ptr_eq(&vm.alive, source);
                if !vm.reclaimable() {
                    return false;
                }
            }
        }
        current && !self.resets.contains_key(cid)
    }

    pub(crate) fn nested_call_limit(&self) -> usize {
        #[cfg(test)]
        if let Some(limit) = self.nested_limit {
            return limit;
        }
        MAX_NESTED_CALLS
    }
    #[cfg(all(test, feature = "codemode-integration-tests"))]
    pub(crate) fn set_nested_call_limit_for_test(&mut self, limit: usize) {
        assert!(self.vms.is_empty());
        self.nested_limit = Some(limit);
    }
    #[cfg(all(test, feature = "codemode-integration-tests"))]
    pub(crate) fn is_empty(&self) -> bool {
        self.vms.is_empty()
    }
    pub(crate) fn owns_live_source(&self, id: &ToolCallId) -> bool {
        self.vms.values().any(|vm| {
            vm.alive.load(Ordering::Acquire)
                && (vm.calls.contains_key(id) || vm.printing.as_ref().is_some_and(|p| &p.id == id))
        })
    }

    pub(crate) fn stage_image(
        &mut self,
        id: &ToolCallId,
        part: tau_proto::ToolResultContentPart,
    ) -> bool {
        let Some(p) = self
            .vms
            .values_mut()
            .filter_map(|vm| vm.printing.as_mut())
            .find(|p| &p.id == id && p.verified.is_none())
        else {
            return false;
        };
        p.verified = Some(part);
        true
    }

    /// Only a committed private success consumes an ordinal. No image or
    /// prepared key enters a callback reply or the VM's retained event queue.
    pub(crate) fn finish_print(&mut self, id: &ToolCallId, outcome: Result<(), &'static str>) {
        let Some(vm) = self
            .vms
            .values_mut()
            .find(|vm| vm.printing.as_ref().is_some_and(|p| &p.id == id))
        else {
            return;
        };
        let pending = vm.printing.take().expect("matched print");
        let reply = if let Some(image) = pending.verified.filter(|_| outcome.is_ok()) {
            let label = match image.media() {
                tau_proto::ToolMedia::Image => "image",
                tau_proto::ToolMedia::Audio => "audio",
            };
            vm.images.push(image);
            serde_json::json!({"ok":format!("[{label} {}]\n", vm.images.len())})
        } else {
            serde_json::json!({"error":outcome.err().unwrap_or("media preparation failed")})
        };
        let _ = pending.reply.try_send(reply);
    }

    pub(crate) fn clear(&mut self) {
        self.resets.clear();
        self.implicit_wait_notices.clear();
        self.vms.clear();
    }

    /// Capture an exact worker retirement for delayed delivery across reload.
    #[cfg(all(test, feature = "codemode-integration-tests"))]
    pub(crate) fn retirement_for_test(&self, key: Key) -> Completed {
        Completed {
            incarnation: self.vms[&key].alive.clone(),
            key,
            outcome: None,
        }
    }

    pub(crate) fn retire_agent(&mut self, agent: &AgentId) {
        self.resets.remove(agent);
        self.implicit_wait_notices.remove(agent);
        self.vms.retain(|(owner, ..), _| owner != agent);
    }

    fn session_limit(&self) -> usize {
        #[cfg(test)]
        if let Some(limit) = self.session_limit {
            return limit;
        }
        MAX_SESSION_VMS
    }

    fn acquire_agent(&mut self, agent: &AgentId) -> Result<Arc<()>, &'static str> {
        self.agent_slots.retain(|_, slot| slot.strong_count() != 0);
        let slot = self.agent_slots.entry(agent.clone()).or_default();
        let agent_slot = slot.upgrade().unwrap_or_default();
        *slot = Arc::downgrade(&agent_slot);
        if Arc::strong_count(&agent_slot) > MAX_AGENT_VMS {
            return Err("exec VM limit reached (128 per agent); reuse an existing vm_id");
        }
        Ok(agent_slot)
    }

    fn acquire_session(&self) -> Option<Arc<()>> {
        (Arc::strong_count(&self.supervisors) <= self.session_limit())
            .then(|| self.supervisors.clone())
    }

    #[cfg(all(test, feature = "codemode-integration-tests"))]
    pub(crate) fn acquire_slots(
        &mut self,
        agent: &AgentId,
    ) -> Result<(Arc<()>, Arc<()>), &'static str> {
        let slot = self.acquire_agent(agent)?;
        Ok((self.acquire_session().ok_or(SESSION_FULL)?, slot))
    }

    /// A single unread terminal or live handle protects the entire owner.
    fn coldest(&self, requester: &AgentId, eligible: impl Fn(&AgentId) -> bool) -> Option<Key> {
        let mut excluded = HashSet::from([requester]);
        let mut candidates = Vec::new();
        for (key, vm) in &self.vms {
            if vm.reclaimable() {
                candidates.push((vm.last_used, key));
            } else {
                excluded.insert(&key.0);
            }
        }
        candidates.sort_unstable();
        candidates
            .into_iter()
            .find_map(|(_, key)| (excluded.insert(&key.0) && eligible(&key.0)).then(|| key.clone()))
    }

    /// Describe only this owner's losses; VM names are quoted data.
    pub(crate) fn reset_notice(&self, cid: &AgentId) -> Option<String> {
        let names = self.resets.get(cid)?;
        let names = format!("{names:?}")
            .replace('<', "\\u003c")
            .replace('>', "\\u003e");
        Some(format!(
            "exec VMs (language, name) {names} were reset while idle because the session VM pool was full. Recreate their globals, helpers and handles before reuse."
        ))
    }

    /// Bind the receipt before interception can edit the text.
    pub(crate) fn is_reset_notice(&self, cid: &AgentId, event: &Event) -> bool {
        matches!(event, Event::AgentPromptSubmitted(prompt)
            if !prompt.inference_activation
                && prompt.submission_source == tau_proto::PromptSubmissionSource::HarnessInternal
                && self.reset_notice(cid).as_ref() == Some(&prompt.text))
    }

    /// An outstanding publication protects this owner from further resets.
    pub(crate) fn commit_reset_notice(&mut self, cid: &AgentId) {
        self.resets.remove(cid);
    }
}

impl crate::Harness {
    /// Validate and enqueue one snippet, admitting only new names.
    pub(crate) fn submit_exec(
        &mut self,
        owner: AgentOwnedInternalToolCall,
        arguments: &CborValue,
    ) -> Result<(), &'static str> {
        let selection = self
            .exec_selection(&owner.call().id)
            .ok_or("exec prompt retired")?;
        let interpreter = selection.interpreter;
        let args = Arguments::parse(arguments, interpreter)?;
        if interpreter == Interpreter::Scheme && args.monitor.is_some() {
            return Err("monitor requires Python");
        }
        // Authorization follows the committed declaration, not a repaired
        // or intercepted request or another feed sharing this VM.
        if args.monitor.unwrap_or(false)
            != self.tool_call_streams_output(owner.conversation_id(), &owner.call().id)
        {
            return Err("monitor must be an explicit boolean in the original exec arguments");
        }
        if args
            .wait_seconds
            .is_some_and(|s| normalize_wait_seconds(s).is_none())
        {
            return Err("wait_seconds must be an integer from 1 to 1440 (1 uses the 2s minimum)");
        }
        if args.code.len() > 32 * 1024 {
            return Err("exec code exceeds 32 KiB");
        }
        let name = args.vm_id.unwrap_or_else(|| "main".into());
        if name.is_empty() || name.len() > 64 {
            return Err("vm_id must contain 1 to 64 bytes");
        }
        let key = (owner.conversation_id().clone(), interpreter, name);
        if !self.runtime_io.codemode.vms.contains_key(&key) {
            self.admit_vm(&key)?;
        }
        let vm = self
            .runtime_io
            .codemode
            .vms
            .get_mut(&key)
            .expect("VM installed");
        if vm.queue.len() >= MAX_QUEUED {
            return Err("exec queue full");
        }
        // Snapshot policy per feed, including when different prompts reuse
        // the same Scheme VM. The policy byte is outside the source limit.
        let mut code = args.code;
        if interpreter == Interpreter::Scheme {
            code.insert(0, char::from(u8::from(selection.implicit_wait)));
        }
        vm.queue.push_back(Job { owner, code });
        vm.advance();
        Ok(())
    }

    fn admit_vm(&mut self, key: &Key) -> Result<(), &'static str> {
        let runtime = &mut self.runtime_io.codemode;
        let agent = runtime.acquire_agent(&key.0)?;
        let worker = runtime.workers.get(&key.1).cloned().ok_or(match key.1 {
            Interpreter::Python => {
                "Python exec worker unavailable; use Tau built with the codemode feature"
            }
            Interpreter::Scheme => {
                "Scheme exec worker unavailable; use Tau built with the codemode feature"
            }
        })?;
        let (vm, assignment) = Vm::new(key.clone(), worker, agent, runtime.nested_call_limit());
        if let Some(session) = runtime.acquire_session() {
            assignment.start(self.runtime_io.tx.clone(), session)?;
        } else {
            // A slot already being reaped is not grounds for another reset.
            if runtime.vms.len() < runtime.session_limit() {
                return Err(SESSION_FULL);
            }
            let victim = self
                .runtime_io
                .codemode
                .coldest(&key.0, |cid| self.exec_owner_done(cid))
                .ok_or(SESSION_FULL)?;
            let runtime = &mut self.runtime_io.codemode;
            // A supervisor may have reported worker death during selection.
            // Wait for its retirement event instead of evicting another VM.
            if runtime
                .vms
                .values()
                .any(|vm| !vm.alive.load(Ordering::Acquire))
            {
                return Err(SESSION_FULL);
            }
            runtime.vms[&victim]
                .successor
                .try_send(assignment)
                .map_err(|_| SESSION_FULL)?;
            runtime.vms.remove(&victim);
            runtime
                .resets
                .entry(victim.0)
                .or_default()
                .insert((victim.1, victim.2));
        }
        self.runtime_io.codemode.vms.insert(key.clone(), vm);
        Ok(())
    }
}

/// Work left to settle after cancelling an exec snippet.
pub(crate) enum CancelledWork {
    /// A queued snippet will never reach its worker.
    Queued(AgentOwnedInternalToolCall),
    /// The interrupted callback no longer consumes its private media.
    Print(ToolCallId),
}

impl Runtime {
    /// Interrupt active execution or remove a queued snippet.
    pub(crate) fn cancel(&mut self, target: &ToolCallId) -> Option<CancelledWork> {
        for vm in self.vms.values_mut() {
            if vm.active.as_ref().is_some_and(|a| &a.call().id == target) {
                vm.cancelled = true;
                let interrupted = vm.printing.take().map(|pending| {
                    let _ = pending
                        .reply
                        .try_send(serde_json::json!({"interrupt":true}));
                    CancelledWork::Print(pending.id)
                });
                vm.events.cancel_wait();
                return interrupted;
            }
            if let Some(i) = vm
                .queue
                .iter()
                .position(|job| &job.owner.call().id == target)
            {
                return vm
                    .queue
                    .remove(i)
                    .map(|job| CancelledWork::Queued(job.owner));
            }
        }
        None
    }
}

/// One incarnation on a session-charged supervisor. Each handoff creates
/// fresh channels; no snippets or callbacks cross the process boundary.
struct Assignment {
    /// Each successor selects its own interpreter even when reusing a slot.
    worker: Worker,
    /// Owner and VM name.
    key: Key,
    /// Identity shared with the central loop.
    incarnation: Arc<AtomicBool>,
    /// Single active snippet mailbox.
    rx: mpsc::Receiver<String>,
    /// Per-agent charge through worker reap.
    agent: Arc<()>,
    /// At most one transfer before teardown.
    successor: mpsc::Receiver<Assignment>,
}

impl Assignment {
    fn start(self, tx: Sender<HarnessEvent>, session: Arc<()>) -> Result<(), &'static str> {
        thread::Builder::new()
            .name("tau-exec".into())
            .spawn(move || {
                let _slot = session;
                let mut current = self;
                loop {
                    if current.incarnation.load(Ordering::Acquire) && !current.run(&tx) {
                        break;
                    }
                    // Process::drop has killed and waited. Even after worker
                    // death, collect a transfer racing the retirement event.
                    drop(current.agent);
                    let Ok(next) = current.successor.recv() else {
                        break;
                    };
                    current = next;
                }
            })
            .map_err(|_| "exec supervisor unavailable")?;
        Ok(())
    }

    fn run(&self, tx: &Sender<HarnessEvent>) -> bool {
        let Self {
            key,
            incarnation,
            rx,
            ..
        } = self;
        let mut process = process::Process::start(&self.worker).ok();
        loop {
            let code = match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(code) => Some(code),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout)
                    if process.as_mut().is_some_and(process::Process::running) =>
                {
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => None,
            };
            if !incarnation.load(Ordering::Acquire) {
                break;
            }
            let outcome = process.as_mut().zip(code).and_then(|(child, code)| {
                child
                    .feed(&code, |request, process| {
                        Callback::exchange(key, incarnation, request, process, tx)
                    })
                    .ok()
            });
            let retired = outcome.is_none();
            if retired {
                incarnation.store(false, Ordering::Release);
            }
            let done = Completed {
                key: key.clone(),
                incarnation: incarnation.clone(),
                outcome,
            };
            if tx
                .send(HarnessEvent::Command(HarnessCommand::ExecCompleted(
                    Box::new(done),
                )))
                .is_err()
            {
                return false;
            }
            if retired {
                break;
            }
        }
        true
    }
}

impl Vm {
    fn reclaimable(&self) -> bool {
        self.alive.load(Ordering::Acquire)
            && self.active.is_none()
            && self.queue.is_empty()
            && self.calls.is_empty()
            && self.events.reclaimable()
    }

    fn new(key: Key, worker: Worker, agent: Arc<()>, nested_limit: usize) -> (Self, Assignment) {
        let (feed, rx) = mpsc::sync_channel(1);
        let (successor, next) = mpsc::sync_channel(1);
        let alive = Arc::new(AtomicBool::new(true));
        let assignment = Assignment {
            worker,
            key,
            incarnation: alive.clone(),
            rx,
            agent,
            successor: next,
        };
        (
            Self {
                successor,
                last_used: Instant::now(),
                events: events::Events::new(events::Limits {
                    max_handles: nested_limit,
                    max_entries: MAX_NESTED_CALLS,
                    update_bytes: 4 * 1024 * 1024,
                    terminal_bytes: 8 * 1024 * 1024,
                }),
                calls: HashMap::new(),
                printing: None,
                images: Vec::new(),
                feed,
                alive,
                active: None,
                cancelled: false,
                queue: VecDeque::new(),
            },
            assignment,
        )
    }

    fn advance(&mut self) {
        if self.active.is_none()
            && let Some(job) = self.queue.pop_front()
        {
            self.active = Some(job.owner);
            self.cancelled = false;
            self.events.handoff();
            // A disconnected supervisor has already enqueued retirement.
            if let Err(mpsc::TrySendError::Full(_)) = self.feed.try_send(job.code) {
                unreachable!("one feed per live VM");
            }
        }
    }
}

/// Optional side channels from a completed worker feed.
#[derive(Default)]
pub(crate) struct Delivery {
    /// Python nested-call deltas, separate from worker print and answer
    /// budgets.
    footer: String,
    finish: Option<(FinishText, Arc<AtomicBool>)>,
    print_user: Option<FinishText>,
    /// None for other languages and jobs without a worker outcome.
    scheme_implicit_wait: Option<bool>,
}

impl crate::Harness {
    pub(crate) fn complete_exec(&mut self, done: Completed) {
        let runtime = &mut self.runtime_io.codemode;
        let Some(vm) = runtime.vms.get_mut(&done.key) else {
            return;
        };
        if !Arc::ptr_eq(&done.incarnation, &vm.alive) {
            return;
        }
        let owner = vm.active.take();
        let footer = vm.events.footer();
        let images = std::mem::take(&mut vm.images);
        let cancelled = vm.cancelled;
        let mut lost = VecDeque::new();
        if done.outcome.is_some() {
            vm.advance();
            if vm.active.is_none() {
                vm.last_used = Instant::now();
                vm.events.idle();
            }
        } else {
            lost = std::mem::take(&mut vm.queue);
            runtime.vms.remove(&done.key);
        }
        let scheme_implicit_wait = done
            .outcome
            .as_ref()
            .filter(|_| done.key.1 == Interpreter::Scheme)
            .map(|v| v.implicit_wait);
        let print_user = done.outcome.as_ref().and_then(|v| v.print_user.clone());
        let finish = done
            .outcome
            .as_ref()
            .and_then(|v| v.finish.clone())
            .map(|text| (text, done.incarnation));
        let result = done.outcome.map_or_else(
            || {
                Err(format!(
                    "{:?} exec worker unavailable or terminated; VM retired",
                    done.key.1
                ))
            },
            |v| match v.result {
                Ok(value) => Ok(format!("{}{value}", v.printed)),
                Err(error) => Err(format!("{}{error}", v.printed)),
            },
        );
        if let Some(owner) = owner {
            self.settle_exec(
                owner,
                result,
                cancelled,
                images,
                Delivery {
                    footer,
                    finish,
                    print_user,
                    scheme_implicit_wait,
                },
            );
        }
        for job in lost {
            self.settle_exec(
                job.owner,
                Err("exec VM retired before this snippet ran".into()),
                false,
                Vec::new(),
                Delivery::default(),
            );
        }
    }

    pub(crate) fn settle_exec(
        &mut self,
        owner: AgentOwnedInternalToolCall,
        mut result: Result<String, String>,
        cancelled: bool,
        images: Vec<tau_proto::ToolResultContentPart>,
        Delivery {
            footer,
            finish,
            print_user,
            scheme_implicit_wait,
        }: Delivery,
    ) {
        let cid = owner.conversation_id();
        let call = owner.call();
        if self.wait_tool_call_ref(cid, &call.id) != call.call_ref
            || self.tool_routing.tool_runtime.tool_agents.get(&call.id) != Some(cid)
            || !self.is_running_tool_call(&call.id)
        {
            return;
        }
        let with_log = |mut text: String| {
            if !footer.is_empty() {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                if !text.is_empty() && !text.ends_with("\n\n") {
                    text.push('\n');
                }
                text.push_str(&footer);
            }
            text
        };
        let omitted = |mut text: String| {
            if !images.is_empty() {
                text.push_str("\n[media omitted]");
            }
            text
        };
        if scheme_implicit_wait == Some(true) {
            self.runtime_io
                .codemode
                .implicit_wait_notices
                .entry(cid.clone())
                .or_insert(ImplicitWaitNotice::Pending);
        }
        if cancelled {
            let output = with_log(omitted(result.unwrap_or_else(|error| error)));
            self.publish_internal_tool_cancellation_output(
                cid,
                &call.id,
                (!output.is_empty()).then_some(output),
            );
            return;
        }
        if (finish.is_some() || print_user.is_some() || !images.is_empty())
            && self.tool_call_streams_output(cid, &call.id)
        {
            let (Ok(mut text) | Err(mut text)) = result;
            text.insert_str(
                0,
                "monitor is text-only; use print or notify instead of media, finish or print_user\n",
            );
            result = Err(text);
        }
        let advisory = if scheme_implicit_wait.is_some()
            && let Some(notice @ ImplicitWaitNotice::Pending) =
                self.runtime_io.codemode.implicit_wait_notices.get_mut(cid)
        {
            *notice = ImplicitWaitNotice::Warned;
            "Scheme waited implicitly. Retrieved results are cached on the handle; another explicit wait cannot consume them again. Use (define r (wait h)) for new calls.\n"
        } else {
            ""
        };
        if !images.is_empty()
            && finish.is_none()
            && let Ok(text) = result
        {
            self.finish_exec_images(&owner, format!("{advisory}{}", with_log(text)), images);
            return;
        }
        let (Ok(text) | Err(text)) = &mut result;
        text.insert_str(0, advisory);
        if let Some((answer, vm)) = finish
            && let Ok(diagnostics) = &result
        {
            if !images.is_empty() {
                self.finish_harness_owned_tool_with_error(
                    cid,
                    call.id.clone(),
                    owner.visible_tool_name().clone(),
                    call.tool_type,
                    omitted(format!(
                        "{advisory}finish cannot be combined with media helpers"
                    )),
                    None,
                );
                return;
            }
            let mut receipt = diagnostics.clone();
            if !receipt.is_empty() {
                receipt.push('\n');
            }
            receipt.push_str("Snippet completed; finish requested. If this turn continues, no answer was delivered. Use saved variables or durable evidence; do not repeat side effects.");
            self.finish_exec_with_request(
                cid,
                tau_proto::ToolResult {
                    captured_output: None,
                    presentation: Default::default(),
                    call_id: call.id.clone(),
                    tool_name: owner.visible_tool_name().clone(),
                    tool_type: call.tool_type,
                    result: CborValue::Text(with_log(receipt)),
                    provider_content: Vec::new(),
                    kind: tau_proto::ToolResultKind::Final,
                    display: None,
                    originator: tau_proto::PromptOriginator::User,
                },
                answer,
                vm,
            );
            return;
        }
        let (result, display) = match (result, print_user) {
            (Ok(text), Some(message)) if self.can_print_user(cid, &call.id) => (
                Ok(text),
                Some(tau_proto::ToolUseState {
                    conversation_text: Some(message.as_str().to_owned()),
                    status: tau_proto::ToolUseStatus::Success,
                    status_text: "ok".into(),
                    ..Default::default()
                }),
            ),
            (Ok(mut text), Some(_)) => {
                let helper = match self.exec_selection(&call.id).map(|s| s.interpreter) {
                    Some(Interpreter::Scheme) => "print-user",
                    _ => "print_user",
                };
                text.push_str(&format!("\nSnippet completed but {helper} requires a foreground user turn and compatible UI. Reply normally; do not repeat side effects."));
                (Err(text), None)
            }
            (result, _) => (result, None),
        };
        let mut host = InternalToolHost::new(self);
        match result {
            Ok(text) => host.finish_tool_with_cbor_result(
                cid,
                call.id.clone(),
                owner.visible_tool_name().clone(),
                call.tool_type,
                CborValue::Text(with_log(text)),
                display,
            ),
            // Keep the CLI diagnostic intact. Provider error headers escape
            // newlines, so only the body carries the multiline footer.
            Err(text) => host.finish_tool_with_error(
                cid,
                call.id.clone(),
                owner.visible_tool_name().clone(),
                call.tool_type,
                omitted(text),
                (!footer.is_empty()).then_some(CborValue::Text(footer)),
            ),
        }
    }
}

// See specs/GATE-model-facing-prompt-guidance.md for the templates and the
// inline Hybrid guidance.
/// Select sandbox guidance for the prompt's resolved model.
pub(crate) fn prompt_fragment(selection: CodemodeSelection) -> tau_proto::PromptFragment {
    if selection.interpreter == Interpreter::Scheme {
        return tau_proto::PromptFragment::new(
            "exec.scheme",
            tau_proto::PromptPriority::new(0),
            include_str!("codemode/scheme.md"),
        );
    }
    let mode = selection.mode;
    tau_proto::PromptFragment::new(
        "exec.python",
        tau_proto::PromptPriority::new(0),
        match mode {
            Codemode::Hybrid => concat!(
                "Prefer `exec` when combining tools and only the final result matters. ",
                "Keep intermediate values in the sandbox, and turn repeated sequences of tool calls into reusable functions.\n\n",
                include_str!("codemode/prompt.md")
            ),
            _ => include_str!("codemode/prompt.md"),
        },
    )
}
struct Handler;

impl InternalToolHandler for Handler {
    fn tool_specs(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            exec_signature: None,
            name: ToolName::new(NAME),
            model_visible_name: None,
            description: Some("Run restricted Python in a named VM (default main). Use the Python tool catalog in the system prompt.".into()),
            tool_type: ToolType::Function,
            parameters: Some(serde_json::json!({
                "type":"object", "properties":{
                    "code":{"type":"string"},"vm_id":{"type":"string"},
                    "wait_seconds":{
                        "type":"integer","minimum":MIN_WAIT_ARGUMENT_SECONDS,"maximum":MAX_WAIT_SECONDS,
                        "description":"Quiet foreground wait from dispatch (default 15s). A value of 1 uses the 2s minimum. Use 120 when you need a slow result. Ready input after 2s or an earlier sibling deadline can background the round sooner. Expiry does not cancel work or join children."
                    }
                },
                "required":["code"],"additionalProperties":false
            })),
            format: None,
            tags: vec![],
            enabled_by_default: false,
            background_support: None,
            cancellable: true,
            provider_scope: None,
            examples: vec![],
        }]
    }
    fn handles(&self, name: &ToolName) -> bool {
        name.as_str() == NAME
    }
    fn handle_event(
        &self,
        host: &mut InternalToolHost<'_>,
        event: &Event,
    ) -> Result<(), HarnessError> {
        let Event::ToolStarted(started) = event else {
            return Ok(());
        };
        let Some((cid, call, name)) = host.internal_started_call(started) else {
            return Ok(());
        };
        let result = host
            .agent_owned_internal_started_call(started)
            .ok_or("Only an agent can invoke exec")
            .and_then(|owner| host.submit_exec(owner, &call.arguments));
        if let Err(error) = result {
            host.finish_tool_with_error(&cid, call.id, name, call.tool_type, error.into(), None);
        }
        Ok(())
    }
}

pub(crate) fn handler() -> Arc<dyn InternalToolHandler> {
    Arc::new(Handler)
}
