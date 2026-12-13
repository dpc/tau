//! Agent-owned, live-only named REPLs. One FIFO per VM, one active feed per
//! FIFO.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::thread;
use std::time::Duration;

use serde::Deserialize;
use tau_config::settings::Codemode;
use tau_proto::{CborValue, Event, ToolCallId, ToolName, ToolSpec, ToolType};

use crate::event::{HarnessCommand, HarnessEvent};
use crate::internal_tools::AgentOwnedInternalToolCall;
use crate::{AgentId, HarnessError, InternalToolHandler, InternalToolHost};

mod bridge;
mod events;
mod process;
mod projection;
pub(crate) use bridge::{Callback, Intent};
pub(crate) use events::Admission;

pub(crate) const NAME: &str = "exec";

/// Render an eligible registration under its effective model-visible name.
pub(crate) fn signature(visible: &ToolName, spec: &ToolSpec) -> String {
    format!(
        "{visible}{}",
        spec.exec_signature.as_deref().expect("eligible exec tool")
    )
}
const MAX_NESTED_CALLS: usize = 1024;
const MAX_SESSION_VMS: usize = 512;
const MAX_AGENT_VMS: usize = 128;
const MAX_QUEUED: usize = 8;
const MIN_WAIT_SECONDS: u64 = 2;
const MAX_WAIT_SECONDS: u64 = 1440;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Arguments {
    /// Restricted Python source, bounded in bytes.
    code: String,
    /// Omitted names select the agent's main VM.
    vm_id: Option<String>,
    /// Optional quiet fallback for the outer invocation only.
    wait_seconds: Option<u64>,
}

/// Read only the dispatch preference, leaving Python source in place.
pub(crate) fn quiet_wait(arguments: &CborValue) -> Option<Duration> {
    let seconds = u64::try_from(tau_proto::cbor_int_field(arguments, "wait_seconds")?).ok()?;
    (MIN_WAIT_SECONDS..=MAX_WAIT_SECONDS)
        .contains(&seconds)
        .then(|| Duration::from_secs(seconds))
}

/// Isolated VM identity within this live harness session.
type Key = (AgentId, String);

struct Job {
    /// Real model declaration, retained until completion.
    owner: AgentOwnedInternalToolCall,
    /// Validated program awaiting execution.
    code: String,
}

struct Vm {
    /// Private sender; dropping it retires the worker off-loop.
    feed: SyncSender<String>,
    /// Unforgeable incarnation, also used to skip retired queued work.
    alive: Arc<AtomicBool>,
    /// VM-local capabilities and unread structured output.
    events: events::Events,
    /// Exact routed calls for which this VM owns a handle.
    calls: HashMap<ToolCallId, RoutedSource>,
    /// Currently submitted original declaration.
    active: Option<AgentOwnedInternalToolCall>,
    /// Cancellation belongs only to the active snippet.
    cancelled: bool,
    /// Submitted, not yet executed snippets.
    queue: VecDeque<Job>,
}

#[derive(Clone, Copy)]
struct RoutedSource {
    /// VM-local event handle.
    handle: u64,
    /// Expose the shell's structured output, including observed process status.
    shell: bool,
    /// The next sequence expected from this shell, and total accepted bytes.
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

/// Central-loop-owned admission and FIFO state. Never persisted or replayed.
#[derive(Default)]
pub(crate) struct Runtime {
    /// One reference per live supervisor, including a retiring agent’s threads.
    supervisors: Arc<()>,
    /// Weak references charge unloading supervisors to their original agent.
    agent_slots: HashMap<AgentId, std::sync::Weak<()>>,
    /// All currently admitted VMs, bounded across the session.
    vms: HashMap<Key, Vm>,
    /// Override the shared live call limit in deterministic routing fixtures.
    #[cfg(test)]
    nested_limit: Option<usize>,
    /// Explicit test worker; production selects a trusted binary sibling.
    #[cfg(test)]
    pub(crate) worker: Option<PathBuf>,
}

impl Runtime {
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
        self.vms
            .values()
            .any(|vm| vm.alive.load(Ordering::Acquire) && vm.calls.contains_key(id))
    }

    pub(crate) fn clear(&mut self) {
        self.vms.clear();
    }

    pub(crate) fn retire_agent(&mut self, agent: &AgentId) {
        self.vms.retain(|(owner, _), _| owner != agent);
    }

    /// Charge both limits until the supervisor reaps its worker.
    pub(crate) fn acquire_slots(
        &mut self,
        agent: &AgentId,
    ) -> Result<(Arc<()>, Arc<()>), &'static str> {
        self.agent_slots.retain(|_, slot| slot.strong_count() != 0);
        let slot = self.agent_slots.entry(agent.clone()).or_default();
        let agent_slot = slot.upgrade().unwrap_or_default();
        *slot = Arc::downgrade(&agent_slot);
        if Arc::strong_count(&agent_slot) > MAX_AGENT_VMS {
            return Err("exec VM limit reached (128 per agent); reuse an existing vm_id");
        }
        if Arc::strong_count(&self.supervisors) > MAX_SESSION_VMS {
            return Err(
                "exec VM limit reached (512 per session); reuse an existing VM or ask the operator to unload an idle VM owner",
            );
        }
        Ok((self.supervisors.clone(), agent_slot))
    }

    pub(crate) fn submit(
        &mut self,
        tx: Sender<HarnessEvent>,
        owner: AgentOwnedInternalToolCall,
        args: Arguments,
    ) -> Result<(), &'static str> {
        if args.code.len() > 32 * 1024 {
            return Err("exec code exceeds 32 KiB");
        }
        let name = args.vm_id.unwrap_or_else(|| "main".into());
        if name.is_empty() || name.len() > 64 {
            return Err("vm_id must contain 1 to 64 bytes");
        }
        let key = (owner.conversation_id().clone(), name);
        if !self.vms.contains_key(&key) {
            let slots = self.acquire_slots(&key.0)?;
            let path = std::env::current_exe()
                .map_err(|_| "exec worker unavailable")?
                .with_file_name("tau-codemode-worker");
            #[cfg(test)]
            let path = self.worker.clone().unwrap_or(path);
            self.vms.insert(
                key.clone(),
                Vm::start(key.clone(), path, tx, slots, self.nested_call_limit())?,
            );
        }
        let vm = self.vms.get_mut(&key).expect("VM installed");
        if vm.queue.len() >= MAX_QUEUED {
            return Err("exec queue full");
        }
        vm.queue.push_back(Job {
            owner,
            code: args.code,
        });
        vm.advance();
        Ok(())
    }

    pub(crate) fn cancel(&mut self, target: &ToolCallId) -> Option<AgentOwnedInternalToolCall> {
        for vm in self.vms.values_mut() {
            if vm.active.as_ref().is_some_and(|a| &a.call().id == target) {
                vm.cancelled = true;
                vm.events.cancel_wait();
                return None;
            }
            if let Some(i) = vm
                .queue
                .iter()
                .position(|job| &job.owner.call().id == target)
            {
                return vm.queue.remove(i).map(|job| job.owner);
            }
        }
        None
    }
}

impl Vm {
    fn start(
        key: Key,
        path: PathBuf,
        tx: Sender<HarnessEvent>,
        supervisor: (Arc<()>, Arc<()>),
        nested_limit: usize,
    ) -> Result<Self, &'static str> {
        let (feed, rx) = mpsc::sync_channel::<String>(1);
        let alive = Arc::new(AtomicBool::new(true));
        let incarnation = alive.clone();
        thread::Builder::new()
            .name("tau-exec".into())
            .spawn(move || {
                let _slot = supervisor;
                let mut process = process::Process::start(&path).ok();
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
                                Callback::exchange(&key, &incarnation, request, process, &tx)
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
                        || retired
                    {
                        break;
                    }
                }
            })
            .map_err(|_| "exec supervisor unavailable")?;
        Ok(Self {
            events: events::Events::new(events::Limits {
                max_handles: nested_limit,
                max_entries: MAX_NESTED_CALLS,
                max_bytes: 4 * 1024 * 1024,
            }),
            calls: HashMap::new(),
            feed,
            alive,
            active: None,
            cancelled: false,
            queue: VecDeque::new(),
        })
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
        let cancelled = vm.cancelled;
        let mut lost = VecDeque::new();
        if done.outcome.is_some() {
            vm.advance();
            if vm.active.is_none() {
                vm.events.idle();
            }
        } else {
            lost = std::mem::take(&mut vm.queue);
            runtime.vms.remove(&done.key);
        }
        let result = done.outcome.map_or_else(
            || Err("exec worker unavailable or terminated; VM retired".into()),
            |v| match v.result {
                Ok(value) => Ok(format!("{}{value}", v.printed)),
                Err(error) => Err(format!("{}{error}", v.printed)),
            },
        );
        if let Some(owner) = owner {
            self.settle_exec(owner, result, cancelled);
        }
        for job in lost {
            self.settle_exec(
                job.owner,
                Err("exec VM retired before this snippet ran".into()),
                false,
            );
        }
    }

    pub(crate) fn settle_exec(
        &mut self,
        owner: AgentOwnedInternalToolCall,
        result: Result<String, String>,
        cancelled: bool,
    ) {
        let cid = owner.conversation_id();
        let call = owner.call();
        if self.wait_tool_call_ref(cid, &call.id) != call.call_ref
            || self.tool_routing.tool_runtime.tool_agents.get(&call.id) != Some(cid)
            || !self.is_running_tool_call(&call.id)
        {
            return;
        }
        if cancelled {
            let output = result.unwrap_or_else(|error| error);
            self.publish_internal_tool_cancellation_output(
                cid,
                &call.id,
                (!output.is_empty()).then_some(output),
            );
            return;
        }
        let mut host = InternalToolHost::new(self);
        match result {
            Ok(text) => host.finish_tool_with_cbor_result(
                cid,
                call.id.clone(),
                owner.visible_tool_name().clone(),
                call.tool_type,
                CborValue::Text(text),
                None,
            ),
            Err(text) => host.finish_tool_with_error(
                cid,
                call.id.clone(),
                owner.visible_tool_name().clone(),
                call.tool_type,
                text,
                None,
            ),
        }
    }
}

struct Handler {
    /// Select guidance for the active model interface.
    mode: Codemode,
}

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
                        "type":"integer","minimum":MIN_WAIT_SECONDS,"maximum":MAX_WAIT_SECONDS,
                        "description":"Quiet foreground wait from dispatch (default 15s). Use 120 when you need a slow result. Ready input after 2s or an earlier sibling deadline can background the round sooner. Expiry does not cancel work or join children."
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
    fn tool_prompt_fragment(&self, _: &ToolName) -> Option<tau_proto::PromptFragment> {
        Some(tau_proto::PromptFragment::new(
            "exec.python",
            tau_proto::PromptPriority::new(0),
            match self.mode {
                Codemode::Hybrid => concat!(
                    "Prefer `exec` when combining tools and only the final result matters. ",
                    "Keep intermediate values in the sandbox, and turn repeated sequences of tool calls into reusable functions.\n\n",
                    include_str!("codemode/prompt.md")
                ),
                _ => include_str!("codemode/prompt.md"),
            },
        ))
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
            .and_then(|owner| {
                let args: Arguments = call
                    .arguments
                    .deserialized()
                    .map_err(|_| "invalid exec arguments")?;
                if args
                    .wait_seconds
                    .is_some_and(|s| !(MIN_WAIT_SECONDS..=MAX_WAIT_SECONDS).contains(&s))
                {
                    return Err("wait_seconds must be an integer from 2 to 1440");
                }
                host.submit_exec(owner, args)
            });
        if let Err(error) = result {
            host.finish_tool_with_error(&cid, call.id, name, call.tool_type, error.into(), None);
        }
        Ok(())
    }
}

pub(crate) fn handler(mode: Codemode) -> Arc<dyn InternalToolHandler> {
    Arc::new(Handler { mode })
}
