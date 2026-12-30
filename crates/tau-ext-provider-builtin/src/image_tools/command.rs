//! Optional Tool peer for an operator's image command. Never loads provider
//! profiles.

use std::error::Error;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::Instant;

use tau_client::{
    ClientError, ExtensionBuilder, ManualRuntimeInput, ManualRuntimePoll, ManualRuntimeWaker,
    TauExtension, TauExtensionRunner,
};
use tau_proto::{
    Configure, Event, EventName, EventSelector, HarnessOutputMessage, ToolRegistrationDeclared,
};

use super::{
    ClientHandle, ClientResult, ImageCall, ImageRuntime, ImageTools, Phase, ToolCallId, ToolName,
};

mod adapter;
#[cfg(test)]
mod tests;
const NAME: &str = "tau-ext-image-command";
const INTERNAL: &str = "command_image";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    command: Vec<String>,
}

fn config(configure: &Configure) -> ClientResult<Config> {
    let invalid =
        || ClientError::handler("image command requires command: [/absolute/program, ...]");
    let cfg = configure
        .config
        .deserialized::<Config>()
        .map_err(|_| invalid())?;
    if !cfg
        .command
        .first()
        .is_some_and(|s| Path::new(s).is_absolute())
        || cfg.command.iter().any(|s| s.contains('\0'))
    {
        return Err(invalid());
    }
    Ok(cfg)
}
fn registration() -> ToolRegistrationDeclared {
    super::declaration(
        ToolName::new(INTERNAL),
        None,
        "Generate one PNG with the operator-configured image command, or edit up to five ordered static PNG, JPEG or WebP blob originals. The command receives the prompt and exact original bytes, including metadata. Returns a blob key, size and MIME type. Originals persist independently of this session.",
    )
}
struct Extension;
impl TauExtension for Extension {
    type State = ();
    fn name(&self) -> &'static str {
        NAME
    }
    fn register(self, builder: &mut ExtensionBuilder<()>) {
        builder.build_identity(tau_client::package_build_identity!());
    }
}
enum Completion {
    Timeout(ToolCallId),
    Generated(ToolCallId, Result<Vec<u8>, &'static str>),
}
struct Runtime {
    tools: ImageTools,
    command: Arc<Vec<String>>,
    tx: mpsc::Sender<Completion>,
    wake: ManualRuntimeWaker,
    jobs: std::collections::HashMap<ToolCallId, std::thread::JoinHandle<()>>,
}
impl Drop for Runtime {
    fn drop(&mut self) {
        self.tools.abandon_all();
        for (_, worker) in self.jobs.drain() {
            let _ = worker.join();
        }
    }
}
impl ImageRuntime for Runtime {
    fn tools(&mut self) -> &mut ImageTools {
        &mut self.tools
    }
    fn timeout_notifier(&self, id: ToolCallId) -> Option<Box<dyn FnOnce() + Send>> {
        let (tx, wake) = (self.tx.clone(), self.wake.clone());
        Some(Box::new(move || {
            let _ = tx.send(Completion::Timeout(id));
            wake.wake();
        }))
    }
    fn start_available_image(
        &mut self,
        call: ImageCall,
        originals: Vec<Vec<u8>>,
        handle: &ClientHandle,
    ) -> ClientResult<()> {
        self.start_available_image_with(call, originals, handle, std::thread::Builder::spawn)
    }
}

impl Runtime {
    fn start_available_image_with(
        &mut self,
        mut call: ImageCall,
        originals: Vec<Vec<u8>>,
        handle: &ClientHandle,
        spawn: impl FnOnce(
            std::thread::Builder,
            Box<dyn FnOnce() + Send>,
        ) -> std::io::Result<std::thread::JoinHandle<()>>,
    ) -> ClientResult<()> {
        if call.expired() {
            return call.time_out(handle);
        }
        let deadline = call.deadline_at;
        let id = call.started.call_id.clone();
        let (cmd, cancel, tx, wake) = (
            self.command.clone(),
            call.cancel.clone(),
            self.tx.clone(),
            self.wake.clone(),
        );
        let prompt = std::mem::take(&mut call.prompt);
        let worker_id = id.clone();
        let task = move || {
            let result = adapter::execute(&cmd, prompt, originals, &cancel, deadline);
            let _ = tx.send(Completion::Generated(worker_id, result));
            wake.wake();
        };
        let Ok(worker) = spawn(std::thread::Builder::new(), Box::new(task)) else {
            return call.report_error("image command setup failed", handle);
        };
        // This loop owns completion consumption, so even a result queued
        // during spawn cannot be consumed until these registrations exist.
        call.phase = Phase::Generating;
        self.tools.calls.insert(id.clone(), call);
        self.tools.workers.insert(id.clone());
        self.jobs.insert(id, worker);
        Ok(())
    }
}

/// Runs the optional local image command Tool peer over standard I/O.
pub fn run_image_command_stdio() -> Result<(), Box<dyn Error>> {
    tau_client::init_logging_for("tau_ext_image_command");
    serve(std::io::stdin(), std::io::stdout())
}

fn serve<R: Read + Send + 'static, W: Write + Send + 'static>(
    reader: R,
    writer: W,
) -> Result<(), Box<dyn Error>> {
    let hello = tau_proto::Hello {
        declaration_inspection: false,
        build_identity: Some(tau_client::package_build_identity!()),
        protocol_version: tau_proto::PROTOCOL_VERSION,
        client_name: NAME.parse()?,
        client_kind: tau_proto::ClientKind::Tool,
        expected_session_id: None,
        capabilities: vec![],
    };
    let Some(connection) = tau_client::prepare_inspection(reader, writer, hello, |configure| {
        config(configure)?;
        Ok(tau_proto::InspectionComplete {
            tools: vec![registration()],
            ..Default::default()
        })
    })?
    else {
        return Ok(());
    };
    connection.run(Extension, run)?
}
fn run<R: Read + Send + 'static, W: Write + Send + 'static>(
    runner: TauExtensionRunner<Extension>,
    reader: R,
    writer: W,
) -> Result<(), Box<dyn Error>> {
    let mut io = runner.start_manual_loop_deferred_startup(reader, writer, ())?;
    let ManualRuntimeInput::Message(HarnessOutputMessage::Configure(configure)) = io.recv()? else {
        return Ok(());
    };
    io.dispatch_one(HarnessOutputMessage::Configure(configure.clone()))?;
    let handle = io.handle();
    let cfg = match config(&configure) {
        Ok(cfg) => cfg,
        Err(e) => {
            handle.config_error(e.to_string())?;
            io.finish()?;
            return Ok(());
        }
    };
    let mut tools = ImageTools::default();
    tools
        .declarations
        .insert(handle.tool_name_scope()?.wire_tool(INTERNAL)?, None);
    io.startup_subscribe_split(
        [EventSelector::Exact(EventName::SESSION_STARTED)],
        [
            EventName::SESSION_STARTED,
            EventName::SESSION_SHUTDOWN,
            EventName::TOOL_STARTED,
            EventName::TOOL_CANCEL_REQUEST,
        ]
        .map(EventSelector::Exact),
    )?;
    io.startup_local_tool(registration())?;
    io.startup_ready(None)?;
    let (tx, rx) = mpsc::channel();
    let mut state = Runtime {
        tools,
        command: Arc::new(cfg.command),
        tx,
        wake: io.waker(),
        jobs: Default::default(),
    };
    loop {
        while let Ok(result) = rx.try_recv() {
            match result {
                Completion::Timeout(id) => state.tools.timeout(&id, &handle)?,
                Completion::Generated(id, result) => {
                    state.jobs.remove(&id);
                    state
                        .tools
                        .generated_result(id, result.map_err(str::to_owned), &handle)?
                }
            }
        }
        match io.try_recv()? {
            ManualRuntimePoll::InputClosed
            | ManualRuntimePoll::Message(HarnessOutputMessage::Disconnect(_)) => break,
            ManualRuntimePoll::Empty => {
                // Re-poll after every wake so a queued cancellation wins.
                state.tools.retry_due(Instant::now(), &handle)?;
                if let Some(at) = state.tools.retry_deadline() {
                    io.wait_for_wake_timeout(at.saturating_duration_since(Instant::now()));
                } else {
                    io.wait_for_wake();
                }
            }
            ManualRuntimePoll::Message(HarnessOutputMessage::BlobResult(result)) => {
                state.handle_image_blob_result(*result, &handle)?
            }
            ManualRuntimePoll::Message(HarnessOutputMessage::Deliver(delivery)) => {
                state.delivery(delivery, &handle)?
            }
            _ => (),
        }
    }
    drop(state);
    let () = io.finish_detached();
    Ok(())
}

impl Runtime {
    /// Replay establishes session identity only; it never starts command work.
    fn delivery(&mut self, d: tau_proto::EventDelivery, handle: &ClientHandle) -> ClientResult<()> {
        match *d.event {
            Event::SessionStarted(s) => {
                if self
                    .tools
                    .session
                    .as_ref()
                    .is_some_and(|id| id != &s.session_id)
                {
                    return Err(ClientError::handler("image command session mismatch"));
                }
                self.tools.session = Some(s.session_id);
            }
            Event::ToolStarted(s) if !d.replay && !d.tool_start_observer => {
                self.start_image_call(s, handle)?
            }
            Event::ToolCancelRequest(c) if !d.replay => {
                self.tools.cancel(&c.target_call_id, handle)?
            }
            Event::SessionShutdown(_) if !d.replay => {
                self.tools.cancel_all(handle)?;
                self.tools.session = None;
            }
            _ => (),
        }
        Ok(())
    }
}
